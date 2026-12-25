//! Minimum pool-size floor for `INTERIORS_HASH` (`0xDA79_3F18 -> 256`, retail
//! `1.0.2.1`, ported from PengVIn `0.3.2`).
//!
//! Replaces the leaf pool-size lookup at `+0x50C_EF40` with an identical walk
//! of the title's chained hash table that clamps ONLY `INTERIORS_HASH` to at
//! least 256 entries. `JOB_CONTEXTS_HASH` (`0x2B86_8553`) is intentionally left
//! untouched here so `crate::batch_contexts` continues to own its expansion.

const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

const INTERIORS_HASH: u32 = 0xDA79_3F18;
const INTERIORS_MIN: u32 = 256;

/// `pool_size(table, buckets, hash, default) -> u32`: `test edx, edx; je +0x2A; mov r10d, edx`.
const POOL_SIZE_RVA: usize = 0x50C_EF40;
const POOL_SIZE_ENTRY: [u8; 7] = [0x85, 0xD2, 0x74, 0x2A, 0x41, 0x89, 0xD2];

/// Entry in the title's chained pool-size hash table.
#[repr(C)]
struct PoolSize {
    hash: u32,
    size: i32,
    next: *const PoolSize,
}

extern "win64" fn pool_size_hook(
    table: *const *const PoolSize,
    buckets: u32,
    hash: u32,
    default: u32,
) -> u32 {
    let mut size = default;
    if buckets != 0 && !table.is_null() {
        // SAFETY: the title's table of `buckets` chains, walked as the original leaf does.
        unsafe {
            let mut entry = *table.add((hash % buckets) as usize);
            while !entry.is_null() {
                if (*entry).hash == hash {
                    if (*entry).size != -1 {
                        size = (*entry).size as u32;
                    }
                    break;
                }
                entry = (*entry).next;
            }
        }
    }
    if hash == INTERIORS_HASH {
        size.max(INTERIORS_MIN)
    } else {
        size
    }
}

/// # Safety
/// The image for `hash` must be mapped at `base..base + size` and title execution
/// must not have started.
pub(super) unsafe fn install(hash: &str, base: usize, size: usize) {
    if hash != BUILD {
        return;
    }
    if POOL_SIZE_RVA
        .checked_add(POOL_SIZE_ENTRY.len())
        .is_none_or(|end| end > size)
    {
        tracing::warn!(
            rva = format_args!("{POOL_SIZE_RVA:#x}"),
            image_size = format_args!("{size:#x}"),
            "interiors pool: pool_size not replaced, RVA outside image"
        );
        return;
    }
    // SAFETY: bounds verified above, exact 7-byte entry verified by `replace`,
    // `pool_size_hook` faithfully replaces the leaf function, title not running yet.
    match unsafe {
        larp_loader::replace(
            base + POOL_SIZE_RVA,
            &POOL_SIZE_ENTRY,
            pool_size_hook as *const () as usize,
        )
    } {
        Ok(()) => tracing::info!(
            rva = format_args!("{POOL_SIZE_RVA:#x}"),
            min_entries = INTERIORS_MIN,
            "interiors pool: pool_size replaced (minimum {INTERIORS_MIN})"
        ),
        Err(error) => tracing::warn!(
            rva = format_args!("{POOL_SIZE_RVA:#x}"),
            %error,
            "interiors pool: pool_size not replaced, keeping retail size"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_only_interiors_hash_and_leaves_job_contexts_untouched() {
        const JOB_CONTEXTS_HASH: u32 = 0x2B86_8553;
        let interiors = PoolSize {
            hash: INTERIORS_HASH,
            size: 128,
            next: std::ptr::null(),
        };
        let jobs = PoolSize {
            hash: JOB_CONTEXTS_HASH,
            size: 3,
            next: &interiors,
        };
        let negative = PoolSize {
            hash: 0x1111_2222,
            size: -1,
            next: &jobs,
        };
        let buckets = [&negative as *const PoolSize];

        assert_eq!(pool_size_hook(buckets.as_ptr(), 1, INTERIORS_HASH, 1), INTERIORS_MIN);
        assert_eq!(pool_size_hook(buckets.as_ptr(), 1, JOB_CONTEXTS_HASH, 1), 3);
        assert_eq!(pool_size_hook(buckets.as_ptr(), 1, 0x1111_2222, 42), 42);
        assert_eq!(pool_size_hook(std::ptr::null(), 0, INTERIORS_HASH, 16), INTERIORS_MIN);
        assert_eq!(pool_size_hook(std::ptr::null(), 0, 0x9999_9999, 7), 7);
    }
}
