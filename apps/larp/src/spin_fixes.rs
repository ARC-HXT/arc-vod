//! Spin and contention fixes on three hot title paths (retail `1.0.2.1`, ported
//! from PengVIn `0.3.1`/`0.3.2` / `larp-more-better`).
//!
//! 1. **`sysCriticalSectionToken::Lock`** (`+0x4B8A`): replaces the blind
//!    `lock cmpxchg` spin phase with test-and-test-and-set + inline `pause`
//!    capped at [`CRITICAL_SPIN_CAP`] iterations before the title's slow wait.
//! 2. **2048-slot MPMC job queue pop** (`+0x4D9_DA60`): rewritten in place
//!    inside its own 80 bytes with `pause` before each retry.
//! 3. **`g_frameheap` bump allocator** (`+0x3_1E30`): detours the allocator
//!    with a div-free LCM + alignment + `lock cmpxchg` fast path (falling back
//!    to the original on overflow or zero alignment). Deliberately omits the
//!    per-thread 8 KiB piece cache so VODKA's `heap_events` (`MARKS` +
//!    `flip_ranges`) sees exact retail cursor bounds without double-detouring
//!    `frameheap_flip` (`+0x267_84B0`).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// Maximum iterations the lock spins before entering the title's slow wait.
const CRITICAL_SPIN_CAP: u32 = 1024;

/// Owner word of a free `sysCriticalSectionToken`.
const CS_FREE: u64 = 0xFFFF_FFFF_0000_0000;

const CRITICAL_SPIN_AT: usize = 0x4B8A;
/// `test ebp, ebp; je slow; movabs r14, FREE; spin: mov rax, r14; lock cmpxchg [rsi], r15;
/// je acquired; call pause; dec ebp; jne spin`.
const CRITICAL_SPIN: [u8; 33] = [
    0x85, 0xED, 0x74, 0x1D, 0x49, 0xBE, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x4C,
    0x89, 0xF0, 0xF0, 0x4C, 0x0F, 0xB1, 0x3E, 0x74, 0x3D, 0xE8, 0x79, 0x6A, 0xF4, 0x04, 0xFF,
    0xCD, 0x75, 0xED,
];
const CRITICAL_SLOW: usize = 0x4BAB;
const CRITICAL_ACQUIRED: usize = 0x4BDF;
const CRITICAL_SLOW_HEAD: [u8; 13] = [
    0x49, 0xBE, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x4C, 0x39, 0xF3,
];
const CRITICAL_ACQUIRED_CODE: [u8; 7] = [0xC7, 0x46, 0x10, 0x01, 0x00, 0x00, 0x00];

/// Stand-in for the spin phase: RSI lock, R15 desired owner word, EBP spin count;
/// R14 and RAX are scratch.
fn critical_spin_stub(base: usize) -> Vec<u8> {
    let mut code = vec![0x85, 0xED, 0x74, 0x00]; // test ebp, ebp; jz exhausted
    let to_exhausted = code.len() - 1;
    code.push(0xB8); // mov eax, CAP
    code.extend(CRITICAL_SPIN_CAP.to_le_bytes());
    code.extend([0x39, 0xC5, 0x0F, 0x47, 0xE8]); // cmp ebp, eax; cmova ebp, eax
    code.extend([0x49, 0xBE]); // movabs r14, FREE
    code.extend(CS_FREE.to_le_bytes());
    let spin = code.len();
    code.extend([0x48, 0x8B, 0x06]); // mov rax, [rsi]
    code.extend([0x4C, 0x39, 0xF0, 0x75, 0x07]); // cmp rax, r14; jne pause
    code.extend([0xF0, 0x4C, 0x0F, 0xB1, 0x3E]); // lock cmpxchg [rsi], r15
    code.extend([0x74, 0x00]); // je acquired
    let to_acquired = code.len() - 1;
    code.extend([0xF3, 0x90, 0xFF, 0xCD, 0x75]); // pause; dec ebp; jnz spin
    code.push((spin as isize - (code.len() + 1) as isize) as i8 as u8);
    let exhausted = code.len();
    code.extend(larp_loader::absolute_jump(base.wrapping_add(CRITICAL_SLOW)));
    let acquired = code.len();
    code.extend(larp_loader::absolute_jump(base.wrapping_add(CRITICAL_ACQUIRED)));
    code[to_exhausted] = (exhausted - (to_exhausted + 1)) as u8;
    code[to_acquired] = (acquired - (to_acquired + 1)) as u8;
    code
}

const MPMC_POP_AT: usize = 0x4D9_DA60;
/// Retail pop + trailing `int3` padding up to `Lock_Leave` (`+0x4D9_DAB0`).
const MPMC_POP: [u8; 80] = [
    0x8B, 0x41, 0x04, 0x41, 0x89, 0xC0, 0x89, 0xC2, 0x41, 0x81, 0xE0, 0xFF, 0x07, 0x00, 0x00, 0x8D,
    0x42, 0x01, 0x46, 0x8B, 0x4C, 0x81, 0x08, 0x41, 0x39, 0xC1, 0x75, 0x20, 0x89, 0xD0, 0xF0, 0x44,
    0x0F, 0xB1, 0x49, 0x04, 0x39, 0xC2, 0x75, 0xDB, 0x4A, 0x8B, 0x84, 0xC1, 0x08, 0x20, 0x00, 0x00,
    0x81, 0xC2, 0x00, 0x08, 0x00, 0x00, 0x42, 0x89, 0x54, 0x81, 0x08, 0xC3, 0x79, 0xC2, 0x31, 0xC0,
    0xC3, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC,
];
/// Same pop with `pause` on both unready-slot and lost-CAS retry paths.
const MPMC_POP_PAUSED: [u8; 80] = [
    0x8B, 0x41, 0x04, 0x41, 0x89, 0xC0, 0x89, 0xC2, 0x41, 0x81, 0xE0, 0xFF, 0x07, 0x00, 0x00, 0x8D,
    0x42, 0x01, 0x46, 0x8B, 0x4C, 0x81, 0x08, 0x41, 0x39, 0xC1, 0x75, 0x20, 0x89, 0xD0, 0xF0, 0x44,
    0x0F, 0xB1, 0x49, 0x04, 0x39, 0xC2, 0x75, 0x1A, 0x4A, 0x8B, 0x84, 0xC1, 0x08, 0x20, 0x00, 0x00,
    0x81, 0xC2, 0x00, 0x08, 0x00, 0x00, 0x42, 0x89, 0x54, 0x81, 0x08, 0xC3, 0x78, 0x08, 0xF3, 0x90,
    0xEB, 0xBE, 0xF3, 0x90, 0xEB, 0xBD, 0x31, 0xC0, 0xC3, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC,
];

const FRAMEHEAP_AT: usize = 0x3_1E30;
/// `push r15..rbx` (eight registers); `sub rsp, 0x38`.
const FRAMEHEAP_ENTRY: [u8; 16] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x38,
];
/// Verified RIP-relative `lea` anchors in `+0x3_1E30`: alignments, bias, base, buffers, states.
const FRAMEHEAP_LEAS: [(usize, [u8; 7], usize); 5] = [
    (0x3_1E45, [0x48, 0x8D, 0x15, 0x74, 0x67, 0x1D, 0x06], 0x620_85C0),
    (0x3_1EB2, [0x48, 0x8D, 0x0D, 0xE7, 0xC3, 0x77, 0x07], 0x77A_E2A0),
    (0x3_1EB9, [0x48, 0x8D, 0x35, 0x50, 0xC4, 0x77, 0x07], 0x77A_E310),
    (0x3_1ECE, [0x48, 0x8D, 0x0D, 0xFB, 0xC2, 0x77, 0x07], 0x77A_E1D0),
    (0x3_1EE0, [0x48, 0x8D, 0x05, 0x59, 0xC4, 0x77, 0x07], 0x77A_E340),
];
const FRAMEHEAP_BUFFER_STRIDE: usize = 0x18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Placed,
    Differs,
    Failed(&'static str),
}

fn lea_target(at: usize, lea: &[u8; 7]) -> usize {
    let displacement = i32::from_le_bytes([lea[3], lea[4], lea[5], lea[6]]);
    (at + lea.len()).wrapping_add_signed(displacement as isize)
}

/// # Safety
/// `base..base + size` is mapped.
unsafe fn holds(base: usize, size: usize, rva: usize, expected: &[u8]) -> bool {
    rva.checked_add(expected.len()).is_some_and(|end| end <= size)
        // SAFETY: inside the mapped image (checked first).
        && unsafe { std::slice::from_raw_parts((base + rva) as *const u8, expected.len()) } == expected
}

/// # Safety
/// The image for `hash` must be mapped at `base..base + size`, stay mapped, and
/// no title thread may be running yet.
pub(super) unsafe fn install(hash: &str, base: usize, size: usize) {
    if hash != BUILD {
        return;
    }
    // SAFETY: caller guarantees mapped idle image for `hash`.
    let done = unsafe {
        [
            ("critical section spin", critical_lock(base, size)),
            ("MPMC job pop", mpmc_pop(base, size)),
            ("frame heap bump", frameheap::install(base, size)),
        ]
    };
    for (what, outcome) in done {
        match outcome {
            Outcome::Placed => tracing::info!("spin fixes: {what} placed"),
            other => tracing::warn!(?other, "spin fixes: {what} left as it is"),
        }
    }
}

/// # Safety
/// As [`install`].
unsafe fn critical_lock(base: usize, size: usize) -> Outcome {
    // SAFETY: checked against mapped image size.
    let ours = unsafe {
        holds(base, size, CRITICAL_SPIN_AT, &CRITICAL_SPIN)
            && holds(base, size, CRITICAL_SLOW, &CRITICAL_SLOW_HEAD)
            && holds(base, size, CRITICAL_ACQUIRED, &CRITICAL_ACQUIRED_CODE)
    };
    if !ours {
        return Outcome::Differs;
    }
    // SAFETY: exact 33-byte spin loop verified above; stub preserves every live register
    // and exits via absolute jumps to verified slow/acquired targets; title not running.
    match unsafe {
        larp_loader::jump_stub(base + CRITICAL_SPIN_AT, &CRITICAL_SPIN, &critical_spin_stub(base))
    } {
        Ok(()) => Outcome::Placed,
        Err(error) => {
            tracing::warn!(%error, "spin fixes: critical section stub");
            Outcome::Failed("the stub could not be placed")
        }
    }
}

/// # Safety
/// As [`install`].
unsafe fn mpmc_pop(base: usize, size: usize) -> Outcome {
    // SAFETY: checked against mapped image size.
    if !unsafe { holds(base, size, MPMC_POP_AT, &MPMC_POP) } {
        return Outcome::Differs;
    }
    // SAFETY: whole leaf function + int3 padding verified above; title not running.
    match unsafe { larp_loader::patch(base + MPMC_POP_AT, &MPMC_POP, &MPMC_POP_PAUSED) } {
        Ok(()) => Outcome::Placed,
        Err(error) => {
            tracing::warn!(%error, "spin fixes: MPMC job pop patch");
            Outcome::Failed("the system would not make it writable")
        }
    }
}

mod frameheap {
    use super::*;

    static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
    /// Absolute addresses of the 5 tables named by `FRAMEHEAP_LEAS`.
    static TABLES: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];

    type Alloc = extern "win64" fn(u64, u64, u64, u64, u64) -> u64;

    fn gcd(mut u: u64, mut v: u64) -> u64 {
        if u == 0 || v == 0 {
            return u | v;
        }
        let shift = (u | v).trailing_zeros();
        u >>= u.trailing_zeros();
        loop {
            v >>= v.trailing_zeros();
            if u > v {
                std::mem::swap(&mut u, &mut v);
            }
            v -= u;
            if v == 0 {
                return u << shift;
            }
        }
    }

    #[inline(always)]
    pub(super) fn lcm(table: u64, caller: u64) -> Option<u64> {
        if table == 0 || caller == 0 {
            return None;
        }
        if table.is_power_of_two()
            && caller.is_power_of_two()
            && table.trailing_zeros() + caller.trailing_zeros() < 64
        {
            return Some(table.max(caller));
        }
        if table == 0x30 && caller.is_power_of_two() && caller <= 1 << 57 {
            return Some(if caller <= 16 { 0x30 } else { caller * 3 });
        }
        (table / gcd(table, caller)).checked_mul(caller)
    }

    #[inline(always)]
    fn rem(x: u64, align: u64) -> u64 {
        if align.is_power_of_two() { x & (align - 1) } else { x % align }
    }

    #[inline(always)]
    pub(super) fn align_up(off: u64, delta: u64, align: u64) -> u64 {
        let sum = delta.wrapping_add(off);
        if rem(sum, align) == 0 {
            off
        } else {
            align
                .wrapping_add(off)
                .wrapping_sub(1)
                .wrapping_sub(rem(align.wrapping_add(sum).wrapping_sub(1), align))
        }
    }

    #[inline(always)]
    pub(super) fn align_down(off: u64, delta: u64, align: u64) -> u64 {
        off.wrapping_sub(rem(delta.wrapping_add(off), align))
    }

    pub(super) fn bump(state: &AtomicU64, size: u32, reverse: bool, delta: u64, align: u64) -> Option<u32> {
        const MAX_OFFSET: u32 = i32::MAX as u32;
        if size > MAX_OFFSET || align == 0 || align > u64::from(MAX_OFFSET) {
            return None;
        }
        let mut seen = state.load(Ordering::Relaxed);
        loop {
            let fwd = seen as u32;
            let rev = (seen >> 32) as u32;
            if fwd > MAX_OFFSET || rev > MAX_OFFSET || fwd > rev {
                return None;
            }
            let (placed, next) = if reverse {
                let top = rev.checked_sub(size)? & 0xFFFF_FF80;
                let aligned = align_down(u64::from(top), delta, align);
                if aligned > u64::from(top) {
                    return None;
                }
                let placed = u32::try_from(aligned).ok()?;
                if placed < fwd || placed > rev {
                    return None;
                }
                (placed, u64::from(fwd) | (u64::from(placed) << 32))
            } else {
                let aligned = align_up(u64::from(fwd), delta, align);
                if aligned < u64::from(fwd) {
                    return None;
                }
                let placed = u32::try_from(aligned).ok()?;
                let end = placed.checked_add(size)?;
                if end > MAX_OFFSET || end > rev {
                    return None;
                }
                (placed, u64::from(end) | (u64::from(rev) << 32))
            };
            match state.compare_exchange_weak(seen, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(placed),
                Err(now) => {
                    std::hint::spin_loop();
                    seen = now;
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn original(size: u64, reverse: u64, class: u64, align: u64, heap: u64) -> u64 {
        // SAFETY: `detour` published the relocated entry before the hook could be reached.
        let original = unsafe { std::mem::transmute::<usize, Alloc>(ORIGINAL.load(Ordering::Acquire)) };
        original(size, reverse, class, align, heap)
    }

    extern "win64" fn alloc(size: u64, reverse: u64, class: u64, align: u64, heap: u64) -> u64 {
        let table = |i: usize| TABLES[i].load(Ordering::Relaxed);
        let (aligns, bias, bases, buffers, states) = (table(0), table(1), table(2), table(3), table(4));
        // SAFETY: the title's alignment table, indexed by the class it passes.
        let table = unsafe { *((aligns + (class as u32 as usize) * 8) as *const u64) };
        let Some(lcm) = lcm(table, align) else {
            return original(size, reverse, class, align, heap);
        };
        let heap_at = heap as u32 as usize;
        // SAFETY: the title's per-heap arrays, indexed by the heap it passes, as its body reads them.
        let (delta, heap_base, state) = unsafe {
            let bias = u64::from(*((bias + heap_at * 4) as *const u32));
            let heap_base = *((bases + heap_at * 8) as *const u64);
            let buffer = *((buffers + heap_at * FRAMEHEAP_BUFFER_STRIDE) as *const u64);
            let state = AtomicU64::from_ptr((states + heap_at * 8) as *mut u64);
            (bias.wrapping_add(heap_base).wrapping_sub(buffer), heap_base, state)
        };
        let Some(size32) = u32::try_from(size).ok().filter(|&s| s <= i32::MAX as u32) else {
            return original(size, reverse, class, align, heap);
        };
        match bump(state, size32, reverse as u8 != 0, delta, lcm) {
            Some(offset) => u64::from(offset).wrapping_add(heap_base),
            None => original(size, reverse, class, align, heap),
        }
    }

    /// # Safety
    /// As [`super::install`].
    pub(super) unsafe fn install(base: usize, size: usize) -> Outcome {
        // SAFETY: checked against mapped image size.
        let ours = unsafe {
            holds(base, size, FRAMEHEAP_AT, &FRAMEHEAP_ENTRY)
                && FRAMEHEAP_LEAS.iter().all(|(at, lea, _)| holds(base, size, *at, lea))
        };
        if !ours || FRAMEHEAP_LEAS.iter().any(|&(at, lea, to)| lea_target(at, &lea) != to) {
            return Outcome::Differs;
        }
        for (table, &(_, _, rva)) in TABLES.iter().zip(&FRAMEHEAP_LEAS) {
            table.store(base + rva, Ordering::Relaxed);
        }
        // SAFETY: verified 16-byte prologue without RIP-relative operands; `alloc`
        // matches the allocator's 5-arg win64 signature; title not running yet.
        match unsafe {
            larp_loader::detour(
                base + FRAMEHEAP_AT,
                &FRAMEHEAP_ENTRY,
                &[],
                alloc as *const () as usize,
                &ORIGINAL,
            )
        } {
            Ok(()) => Outcome::Placed,
            Err(error) => {
                tracing::warn!(%error, "spin fixes: frame heap detour");
                Outcome::Failed("the detour could not be placed")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::frameheap::{align_down, align_up, bump, lcm};
    use super::*;

    #[test]
    fn lea_targets_and_spin_stub_assemble_cleanly() {
        for &(at, lea, to) in &FRAMEHEAP_LEAS {
            assert_eq!(lea_target(at, &lea), to);
        }
        let stub = critical_spin_stub(0x1_4000_0000);
        assert!(stub.len() <= 128, "unexpected spin stub size: {}", stub.len());
    }

    #[test]
    fn frameheap_lcm_and_alignment_match_expected_values() {
        assert_eq!(lcm(0, 16), None);
        assert_eq!(lcm(16, 0), None);
        assert_eq!(lcm(16, 256), Some(256));
        assert_eq!(lcm(0x30, 16), Some(0x30));
        assert_eq!(lcm(0x30, 32), Some(96));
        assert_eq!(lcm(0x30, 64), Some(192));
        assert_eq!(lcm(12, 18), Some(36));

        assert_eq!(align_up(0, 0, 16), 0);
        assert_eq!(align_up(1, 0, 16), 16);
        assert_eq!(align_up(0, 8, 16), 8);
        assert_eq!(align_up(5, 0, 0x30), 0x30);
        assert_eq!(align_down(0x35, 0, 0x30), 0x30);
        assert_eq!(align_down(0x40, 8, 16), 0x38);
    }

    #[test]
    fn frameheap_bump_advances_forward_and_reverse_without_overlap() {
        let state = AtomicU64::new(0x1000u64 << 32);
        assert_eq!(bump(&state, 0x20, false, 0, 16), Some(0));
        assert_eq!(state.load(Ordering::Relaxed) as u32, 0x20);
        assert_eq!(bump(&state, 0x100, true, 0, 128), Some(0xF00));
        assert_eq!((state.load(Ordering::Relaxed) >> 32) as u32, 0xF00);
        // Oversized request returns None and leaves state untouched.
        let before = state.load(Ordering::Relaxed);
        assert_eq!(bump(&state, 0xF00, false, 0, 16), None);
        assert_eq!(state.load(Ordering::Relaxed), before);
    }
}
