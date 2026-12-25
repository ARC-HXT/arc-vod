//! Virtual drives over host folders: on the console, title storage is a
//! drive of its own, and titles build paths on that assumption.
//!
//! Every title import that takes a path is bound here. A path on a virtual
//! drive (`X:\..`, `X:/..`, `X:`, `\\?\X:\..`) is rewritten to the host
//! folder behind it and handed to the host's own function; any other path
//! goes to the host unchanged. A rewritten narrow path goes to the host's
//! wide twin, so host folders outside the ANSI code page work; never to our
//! wide wrapper, which would rewrite the host path a second time when its
//! drive letter is mounted too. Letters are chosen among those the host
//! does not use, so no host drive is hidden.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BAD_UNIT, ERROR_DEVICE_REMOVED, ERROR_DEV_NOT_EXIST,
    ERROR_FILE_INVALID, ERROR_FILE_NOT_FOUND, ERROR_GEN_FAILURE, ERROR_IO_DEVICE,
    ERROR_MEDIA_CHANGED, ERROR_NOT_DOS_DISK, ERROR_NOT_READY, ERROR_NO_SUCH_DEVICE,
    ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND, ERROR_SECTOR_NOT_FOUND, ERROR_SEM_TIMEOUT,
    ERROR_UNRECOGNIZED_VOLUME, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
use windows_sys::Win32::Storage::FileSystem::{FILE_BEGIN, FILE_CURRENT, GetLogicalDrives};

use crate::{HleExport, HleModule, hle_export};

/// The host's own function: what the import would have been bound to.
macro_rules! host {
    ($dll:literal, $name:literal: $ty:ty) => {{
        static ADDRESS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let address = *ADDRESS.get_or_init(|| {
            crate::host::function($dll, $name)
                .unwrap_or_else(|| panic!("the host lacks {}!{}", $dll, $name))
        });
        // SAFETY: the host exports this function with this signature.
        unsafe { std::mem::transmute::<usize, $ty>(address) }
    }};
}
pub(crate) use host;

/// Mounted drives: upper-case letter and host root (UTF-16, no trailing
/// separator except at a drive root, no NUL).
static DRIVES: Mutex<Vec<(u16, Vec<u16>)>> = Mutex::new(Vec::new());

fn drives() -> MutexGuard<'static, Vec<(u16, Vec<u16>)>> {
    DRIVES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Gives the host folder `root` a drive letter (the same one if it already
/// has one): the highest letter neither the host nor another mount uses.
pub fn mount(root: &Path) -> Option<char> {
    let wide = root_wide(root);
    let mut drives = drives();
    if let Some(&(letter, _)) = drives.iter().find(|(_, r)| *r == wide) {
        return char::from_u32(letter.into());
    }
    // SAFETY: no arguments.
    let host = unsafe { GetLogicalDrives() };
    let letter = (b'D'..=b'Z').rev().find(|&l| {
        host >> (l - b'A') & 1 == 0 && !drives.iter().any(|(m, _)| *m == u16::from(l))
    })?;
    tracing::debug!(drive = %char::from(letter), root = %root.display(), "virtual drive: mounted");
    drives.push((letter.into(), wide));
    Some(letter.into())
}

/// Gives the host folder `root` a drive letter the console fixes (titles
/// open their package as `G:\..` and temporary files as `T:\..`). A host
/// drive of that letter is hidden from the title.
pub fn mount_at(letter: char, root: &Path) {
    let letter = letter.to_ascii_uppercase();
    let Some(index) = u32::from(letter)
        .checked_sub(u32::from('A'))
        .filter(|i| *i < 26)
    else {
        return;
    };
    // SAFETY: no arguments.
    let hides_host_drive = unsafe { GetLogicalDrives() } >> index & 1 != 0;
    tracing::debug!(drive = %letter, root = %root.display(), hides_host_drive, "virtual drive: mounted");
    let mut drives = drives();
    drives.retain(|(l, _)| u32::from(*l) != u32::from(letter));
    drives.push((letter as u16, root_wide(root)));
}

/// `root` as UTF-16, absolute, without trailing separators (a drive root
/// keeps its own).
fn root_wide(root: &Path) -> Vec<u16> {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_owned());
    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    let minimum = if wide.starts_with(&VERBATIM) { VERBATIM.len() + 3 } else { 3 };
    while wide.len() > minimum && wide.last().is_some_and(|c| SEPARATORS.contains(c)) {
        wide.pop();
    }
    wide
}

const SEPARATORS: [u16; 2] = [b'\\' as u16, b'/' as u16];
const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];

/// Host paths from this length on take the `\\?\` form, which lifts the
/// host's MAX_PATH limit (248 characters for a directory, 260 for a file).
const LONG: usize = 248;

/// Maximum NUL scan, in code units for wide paths or bytes for ANSI.
const PATH_CAP: usize = 32_768;

/// Normalize only the virtual tail, never popping part of the mount root.
/// Use the output itself as the component stack, including for short paths.
/// Adapted from Selene0623, VODKA #4044 (GPL-3.0-or-later).
fn push_tail(out: &mut Vec<u16>, tail: &[u16]) {
    let backslash = u16::from(b'\\');
    let dot = u16::from(b'.');
    let root = out.len();
    for part in tail.split(|c| SEPARATORS.contains(c)) {
        match part {
            [] => {}
            [d] if *d == dot => {}
            [d, e] if [*d, *e] == [dot; 2] => {
                let keep = out[root..].iter().rposition(|&c| c == backslash).unwrap_or(0);
                out.truncate(root + keep);
            }
            _ => {
                if out.last() != Some(&backslash) {
                    out.push(backslash);
                }
                out.extend_from_slice(part);
            }
        }
    }
    // Preserve directory syntax, including the existing bare drive mapping.
    if (tail.is_empty() || tail.last().is_some_and(|c| SEPARATORS.contains(c)))
        && out.last() != Some(&backslash)
    {
        out.push(backslash);
    }
}

/// The host path, NUL-terminated, for `path` (without its NUL) if it is on
/// a virtual drive.
pub(crate) fn translate(path: &[u16]) -> Option<Vec<u16>> {
    let (prefix, rest) = match path.strip_prefix(&VERBATIM[..]) {
        Some(rest) => (&VERBATIM[..], rest),
        None => (&[][..], path),
    };
    let &[letter, colon, ..] = rest else {
        return None;
    };
    if colon != u16::from(b':') {
        return None;
    }
    let letter = u8::try_from(letter).ok().filter(u8::is_ascii_alphabetic)?;
    let letter = u16::from(letter.to_ascii_uppercase());
    let drives = drives();
    let (_, root) = drives.iter().find(|(l, _)| *l == letter)?;
    Some(mounted_path(prefix, root, &rest[2..]))
}

fn mounted_path(prefix: &[u16], root: &[u16], tail: &[u16]) -> Vec<u16> {
    let join = !root.last().is_some_and(|c| SEPARATORS.contains(c))
        && !tail.first().is_some_and(|c| SEPARATORS.contains(c));
    let verbatim = !prefix.is_empty() || root.len() + usize::from(join) + tail.len() >= LONG;
    let mut out = Vec::with_capacity(root.len() + tail.len() + 10);
    if !verbatim || root.starts_with(&VERBATIM) {
        out.extend_from_slice(root);
    } else {
        out.extend_from_slice(&VERBATIM);
        if let Some(unc) = root.strip_prefix(&[u16::from(b'\\'); 2][..]) {
            out.extend("UNC\\".encode_utf16());
            out.extend_from_slice(unc);
        } else {
            out.extend_from_slice(root);
        }
    }
    push_tail(&mut out, tail);
    out.push(0);
    out
}

/// A title's wide path: the host path when it is on a virtual drive, else
/// the title's own pointer.
struct Wide(*const u16, Option<Vec<u16>>);

impl Wide {
    fn ptr(&self) -> *const u16 {
        self.1.as_ref().map_or(self.0, |p| p.as_ptr())
    }
}

fn wide(path: *const u16) -> Wide {
    if path.is_null() {
        return Wide(path, None);
    }
    // SAFETY: the title passes a NUL-terminated path.
    let path_slice = unsafe {
        let len = (0..PATH_CAP).take_while(|&i| *path.add(i) != 0).count();
        if len == PATH_CAP {
            return Wide(path, None);
        }
        std::slice::from_raw_parts(path, len)
    };
    let host = translate(path_slice);
    trace(path_slice, host.as_deref());
    Wide(path, host)
}

/// Title paths and translated host paths appear only in opt-in trace diagnostics.
fn trace(path: &[u16], host: Option<&[u16]>) {
    tracing::trace!(
        path = %String::from_utf16_lossy(path),
        host = host.map(|h| String::from_utf16_lossy(&h[..h.len() - 1])),
        "title path: passed to the host"
    );
}

/// A narrow path (ANSI code page, as the host decodes it) on a virtual
/// drive, as a wide host path.
fn narrow(path: *const c_char) -> Option<Vec<u16>> {
    if path.is_null() {
        return None;
    }
    // SAFETY: the title passes a NUL-terminated path.
    let bytes = unsafe {
        let len = (0..PATH_CAP).take_while(|&i| *path.add(i) != 0).count();
        if len == PATH_CAP {
            return None;
        }
        std::slice::from_raw_parts(path.cast::<u8>(), len)
    };
    // The drive part is ASCII in every code page; decode only candidates.
    match bytes.strip_prefix(br"\\?\").unwrap_or(bytes) {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => {}
        _ => {
            tracing::trace!(path = %String::from_utf8_lossy(bytes), "title path: passed to the host");
            return None;
        }
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: sizing call, then a call with room for `n` units.
    let wide = unsafe {
        let n = MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0);
        let mut wide = vec![0u16; usize::try_from(n).ok()?];
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n);
        wide
    };
    let host = translate(&wide);
    trace(&wide, host.as_deref());
    host
}

/// An ASCII mode string (`"rb"`, `"w, ccs=UTF-8"`) for a wide CRT call.
fn widen(mode: *const c_char) -> Vec<u16> {
    if mode.is_null() {
        return vec![0];
    }
    // SAFETY: a NUL-terminated mode string.
    let bytes = unsafe { CStr::from_ptr(mode) }.to_bytes();
    bytes.iter().map(|&b| u16::from(b)).chain([0]).collect()
}

type Handle = *mut c_void;
type File = *mut c_void;

/// Default maximum wait for a transiently disconnected storage volume (such as
/// a USB NVMe enclosure resetting under heavy streaming) to remount.
const DEFAULT_RECONNECT_SECS: u64 = 60;
const RECONNECT_POLL_MS: u64 = 250;

/// Win32 errors that indicate a storage device transiently disconnected, reset,
/// or remounted beneath an open handle.
pub(super) fn is_device_disconnect_code(code: u32) -> bool {
    matches!(
        code,
        ERROR_BAD_UNIT
            | ERROR_NOT_READY
            | ERROR_NOT_DOS_DISK
            | ERROR_SECTOR_NOT_FOUND
            | ERROR_GEN_FAILURE
            | ERROR_DEV_NOT_EXIST
            | ERROR_SEM_TIMEOUT
            | ERROR_NO_SUCH_DEVICE
            | ERROR_OPERATION_ABORTED
            | ERROR_UNRECOGNIZED_VOLUME
            | ERROR_FILE_INVALID
            | ERROR_MEDIA_CHANGED
            | ERROR_IO_DEVICE
            | ERROR_DEVICE_REMOVED
    )
}

/// Configured drive-reconnect wait (`LARP_DSTORAGE_RECONNECT_SECS`, default 60 s,
/// `0` disables recovery, clamped to `0..=300` s).
pub(super) fn reconnect_timeout() -> Duration {
    static TIMEOUT: OnceLock<Duration> = OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        let secs = std::env::var("LARP_DSTORAGE_RECONNECT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(DEFAULT_RECONNECT_SECS, |s| s.min(300));
        Duration::from_secs(secs)
    })
}

/// Returns `true` when `wide_nul` names a drive-letter host path (`X:\...` or
/// `\\?\X:\...`) whose drive letter is currently absent from `GetLogicalDrives()`.
pub(super) fn drive_missing_wide(wide_nul: &[u16]) -> bool {
    let slice = wide_nul.strip_prefix(&VERBATIM).unwrap_or(wide_nul);
    let [letter, colon, ..] = slice else {
        return false;
    };
    if *colon != u16::from(b':') {
        return false;
    }
    let Ok(byte) = u8::try_from(*letter) else {
        return false;
    };
    if !byte.is_ascii_alphabetic() {
        return false;
    }
    let idx = (byte.to_ascii_uppercase() - b'A') as u32;
    // SAFETY: no arguments.
    (unsafe { GetLogicalDrives() } >> idx) & 1 == 0
}

/// Resolves a title wide path (translating virtual drives) into an owned
/// NUL-terminated UTF-16 host path suitable for reopening after a drive reset.
pub(super) fn resolve_wide_path(path: *const u16) -> Option<Vec<u16>> {
    if path.is_null() {
        return None;
    }
    let w = wide(path);
    if let Some(rewritten) = w.1 {
        return Some(rewritten);
    }
    // SAFETY: `path` is a NUL-terminated UTF-16 string within `PATH_CAP`.
    unsafe {
        let len = (0..PATH_CAP).take_while(|&i| *path.add(i) != 0).count();
        if len == PATH_CAP {
            return None;
        }
        let mut out = Vec::with_capacity(len + 1);
        out.extend_from_slice(std::slice::from_raw_parts(path, len));
        out.push(0);
        Some(out)
    }
}

/// Opens a resolved host path read-only (`GENERIC_READ`, `FILE_SHARE_READ`,
/// `OPEN_EXISTING`), waiting up to [`reconnect_timeout`] if the underlying
/// volume momentarily disappeared.
pub(super) fn open_readonly_wide_with_retry(
    host_path: &[u16],
    share: u32,
    flags: u32,
    hint: &str,
) -> (Handle, u32) {
    use windows_sys::Win32::Foundation::GetLastError;
    const GENERIC_READ: u32 = 0x8000_0000;
    const OPEN_EXISTING: u32 = 3;
    let create = host!("kernel32.dll", "CreateFileW": extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle);
    let handle = create(
        host_path.as_ptr(),
        GENERIC_READ,
        share,
        std::ptr::null(),
        OPEN_EXISTING,
        flags,
        std::ptr::null_mut(),
    );
    if handle != INVALID_HANDLE_VALUE {
        return (handle, 0);
    }
    // SAFETY: plain call right after failed CreateFileW.
    let mut err = unsafe { GetLastError() };
    let timeout = reconnect_timeout();
    let transient_open = !timeout.is_zero()
        && (is_device_disconnect_code(err)
            || (matches!(err, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_ACCESS_DENIED)
                && drive_missing_wide(host_path)));
    if !transient_open {
        return (handle, err);
    }
    let started = Instant::now();
    tracing::warn!(
        archive = hint,
        win32_error = err,
        timeout_s = timeout.as_secs(),
        "storage: volume offline while opening read-only file; waiting for reconnect"
    );
    let mut present_permanent_streak = 0u32;
    while started.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(RECONNECT_POLL_MS));
        let retry = create(
            host_path.as_ptr(),
            GENERIC_READ,
            share,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        );
        if retry != INVALID_HANDLE_VALUE && !retry.is_null() {
            tracing::warn!(
                archive = hint,
                elapsed_ms = started.elapsed().as_millis(),
                "storage: volume reconnected; reopened read-only file"
            );
            return (retry, 0);
        }
        // SAFETY: plain call right after failed CreateFileW.
        err = unsafe { GetLastError() };
        if !is_device_disconnect_code(err) && !drive_missing_wide(host_path) {
            present_permanent_streak += 1;
            if present_permanent_streak >= 8 {
                break;
            }
        } else {
            present_permanent_streak = 0;
        }
    }
    tracing::error!(
        archive = hint,
        win32_error = err,
        elapsed_ms = started.elapsed().as_millis(),
        "storage: timed out waiting for disconnected volume during open"
    );
    (INVALID_HANDLE_VALUE, err)
}

// Tracked read-only title handles opened on virtual drives (e.g. `G:\...`).
// A 1024-bucket refcounted bloom keeps non-file `CloseHandle` / `SetFilePointer`
// on a single atomic load with zero locks.
const TRACKED_BUCKET_MASK: usize = 1023;
static TRACKED_BUCKETS: [AtomicU32; 1024] = [const { AtomicU32::new(0) }; 1024];
static RECOVERED_SHADOWS: AtomicUsize = AtomicUsize::new(0);
static NEXT_TRACKED_ID: AtomicU64 = AtomicU64::new(1);
static READONLY_FILES: OnceLock<RwLock<HashMap<usize, TrackedReadOnly>>> = OnceLock::new();

struct TrackedReadOnly {
    id: u64,
    host_path: Vec<u16>,
    share: u32,
    flags: u32,
    offset: u64,
    shadow: Option<usize>,
}

#[inline]
fn handle_bucket(handle: usize) -> usize {
    ((handle >> 2) ^ (handle >> 12)) & TRACKED_BUCKET_MASK
}

#[inline]
fn maybe_tracked(handle: Handle) -> bool {
    let key = handle as usize;
    key != 0
        && handle != INVALID_HANDLE_VALUE
        && TRACKED_BUCKETS[handle_bucket(key)].load(Ordering::Acquire) != 0
}

fn readonly_map() -> &'static RwLock<HashMap<usize, TrackedReadOnly>> {
    READONLY_FILES.get_or_init(|| RwLock::new(HashMap::new()))
}

fn is_readonly_existing(access: u32, disposition: u32) -> bool {
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const FILE_WRITE_DATA: u32 = 0x0002;
    const FILE_APPEND_DATA: u32 = 0x0004;
    const DELETE: u32 = 0x0001_0000;
    const OPEN_EXISTING: u32 = 3;
    disposition == OPEN_EXISTING
        && (access & (GENERIC_WRITE | GENERIC_ALL | FILE_WRITE_DATA | FILE_APPEND_DATA | DELETE) == 0)
}

fn track_readonly(handle: Handle, host_path: Vec<u16>, share: u32, flags: u32) {
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return;
    }
    let key = handle as usize;
    let id = NEXT_TRACKED_ID.fetch_add(1, Ordering::Relaxed);
    let displaced_shadow = {
        let mut map = readonly_map().write().unwrap_or_else(|e| e.into_inner());
        let prev = map.insert(
            key,
            TrackedReadOnly {
                id,
                host_path,
                share,
                flags,
                offset: 0,
                shadow: None,
            },
        );
        if prev.is_none() {
            TRACKED_BUCKETS[handle_bucket(key)].fetch_add(1, Ordering::Release);
            None
        } else if let Some(old) = prev
            && let Some(shadow) = old.shadow
        {
            RECOVERED_SHADOWS.fetch_sub(1, Ordering::AcqRel);
            Some(shadow)
        } else {
            None
        }
    };
    if let Some(shadow) = displaced_shadow {
        let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(Handle) -> i32);
        close(shadow as Handle);
    }
}

fn active_handle_for(handle: Handle) -> Handle {
    if RECOVERED_SHADOWS.load(Ordering::Acquire) == 0 || !maybe_tracked(handle) {
        return handle;
    }
    let map = readonly_map().read().unwrap_or_else(|e| e.into_inner());
    map.get(&(handle as usize))
        .and_then(|entry| entry.shadow)
        .map_or(handle, |s| s as Handle)
}

fn recover_tracked_handle(orig: Handle, failed_active: Handle, sync_seek: bool) -> Option<Handle> {
    if !maybe_tracked(orig) || reconnect_timeout().is_zero() {
        return None;
    }
    let (snap_id, host_path, share, flags, offset) = {
        let map = readonly_map().read().unwrap_or_else(|e| e.into_inner());
        let entry = map.get(&(orig as usize))?;
        if let Some(cur) = entry.shadow
            && cur != failed_active as usize
        {
            return Some(cur as Handle);
        }
        (entry.id, entry.host_path.clone(), entry.share, entry.flags, entry.offset)
    };
    let name = String::from_utf16_lossy(&host_path[..host_path.len().saturating_sub(1)]);
    let hint = name.rsplit(['\\', '/']).next().unwrap_or(&name);
    let (fresh, _) = open_readonly_wide_with_retry(&host_path, share, flags, hint);
    if fresh == INVALID_HANDLE_VALUE || fresh.is_null() {
        return None;
    }
    if sync_seek {
        let set_ptr = host!("kernel32.dll", "SetFilePointerEx": extern "system" fn(Handle, i64, *mut i64, u32) -> i32);
        let mut landed = 0i64;
        if set_ptr(fresh, offset as i64, &mut landed, FILE_BEGIN) == 0 {
            let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(Handle) -> i32);
            close(fresh);
            return None;
        }
    }
    let mut map = readonly_map().write().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = map.get_mut(&(orig as usize)) else {
        drop(map);
        let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(Handle) -> i32);
        close(fresh);
        return None;
    };
    // Guard against ABA handle reuse if `orig` was closed and reallocated while we waited.
    if entry.id != snap_id {
        drop(map);
        let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(Handle) -> i32);
        close(fresh);
        return None;
    }
    if let Some(cur) = entry.shadow
        && cur != failed_active as usize
    {
        drop(map);
        let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(Handle) -> i32);
        close(fresh);
        return Some(cur as Handle);
    }
    let old_shadow = entry.shadow.replace(fresh as usize);
    if old_shadow.is_none() {
        RECOVERED_SHADOWS.fetch_add(1, Ordering::AcqRel);
    }
    drop(map);
    if let Some(old) = old_shadow {
        let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(Handle) -> i32);
        close(old as Handle);
    }
    Some(fresh)
}

fn query_file_offset(handle: Handle) -> Option<u64> {
    let set_ptr = host!("kernel32.dll", "SetFilePointerEx": extern "system" fn(Handle, i64, *mut i64, u32) -> i32);
    let mut pos = 0i64;
    if set_ptr(handle, 0, &mut pos, FILE_CURRENT) != 0 && pos >= 0 {
        Some(pos as u64)
    } else {
        None
    }
}

// kernel32 and its file API sets.

pub extern "system" fn CreateFileW(
    path: *const u16,
    access: u32,
    share: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: Handle,
) -> Handle {
    use windows_sys::Win32::Foundation::SetLastError;
    let p = wide(path);
    let readonly_virtual = p.1.is_some() && is_readonly_existing(access, disposition) && security.is_null() && template.is_null();
    if readonly_virtual
        && let Some(host_path) = p.1
    {
        let name = String::from_utf16_lossy(&host_path[..host_path.len().saturating_sub(1)]);
        let hint = name.rsplit(['\\', '/']).next().unwrap_or(&name);
        let (handle, err) = open_readonly_wide_with_retry(&host_path, share, flags, hint);
        if handle != INVALID_HANDLE_VALUE {
            track_readonly(handle, host_path, share, flags);
        } else {
            // SAFETY: preserve Win32 error for the title.
            unsafe { SetLastError(err) };
        }
        return handle;
    }
    host!("kernel32.dll", "CreateFileW": extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle)(
        p.ptr(),
        access,
        share,
        security,
        disposition,
        flags,
        template,
    )
}

pub extern "system" fn CreateFileA(
    path: *const c_char,
    access: u32,
    share: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: Handle,
) -> Handle {
    use windows_sys::Win32::Foundation::SetLastError;
    match narrow(path) {
        Some(p) => {
            if is_readonly_existing(access, disposition) && security.is_null() && template.is_null() {
                let name = String::from_utf16_lossy(&p[..p.len().saturating_sub(1)]);
                let hint = name.rsplit(['\\', '/']).next().unwrap_or(&name);
                let (handle, err) = open_readonly_wide_with_retry(&p, share, flags, hint);
                if handle != INVALID_HANDLE_VALUE {
                    track_readonly(handle, p, share, flags);
                } else {
                    // SAFETY: preserve Win32 error for the title.
                    unsafe { SetLastError(err) };
                }
                return handle;
            }
            host!("kernel32.dll", "CreateFileW": extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle)(
                p.as_ptr(),
                access,
                share,
                security,
                disposition,
                flags,
                template,
            )
        }
        None => {
            host!("kernel32.dll", "CreateFileA": extern "system" fn(*const c_char, u32, u32, *const c_void, u32, u32, Handle) -> Handle)(
                path,
                access,
                share,
                security,
                disposition,
                flags,
                template,
            )
        }
    }
}

/// Used by Bink.
pub extern "system" fn CreateFile2(
    path: *const u16,
    access: u32,
    share: u32,
    disposition: u32,
    params: *const c_void,
) -> Handle {
    use windows_sys::Win32::Foundation::SetLastError;
    let p = wide(path);
    if is_readonly_existing(access, disposition)
        && params.is_null()
        && let Some(host_path) = p.1
    {
        let (handle, err) = open_readonly_wide_with_retry(&host_path, share, 0, "CreateFile2");
        if handle == INVALID_HANDLE_VALUE {
            // SAFETY: restore exact Win32 error for caller.
            unsafe { SetLastError(err) };
        } else {
            track_readonly(handle, host_path, share, 0);
        }
        return handle;
    }
    host!("kernel32.dll", "CreateFile2": extern "system" fn(*const u16, u32, u32, u32, *const c_void) -> Handle)(
        p.ptr(),
        access,
        share,
        disposition,
        params,
    )
}

pub extern "system" fn DeleteFileA(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("kernel32.dll", "DeleteFileW": extern "system" fn(*const u16) -> i32)(p.as_ptr())
        }
        None => {
            host!("kernel32.dll", "DeleteFileA": extern "system" fn(*const c_char) -> i32)(path)
        }
    }
}

pub extern "system" fn DeleteFileW(path: *const u16) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "DeleteFileW": extern "system" fn(*const u16) -> i32)(p.ptr())
}

pub extern "system" fn RemoveDirectoryW(path: *const u16) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "RemoveDirectoryW": extern "system" fn(*const u16) -> i32)(p.ptr())
}

pub extern "system" fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "SetFileAttributesW": extern "system" fn(*const u16, u32) -> i32)(
        p.ptr(),
        attributes,
    )
}

pub extern "system" fn GetFileAttributesA(path: *const c_char) -> u32 {
    match narrow(path) {
        Some(p) => {
            host!("kernel32.dll", "GetFileAttributesW": extern "system" fn(*const u16) -> u32)(
                p.as_ptr(),
            )
        }
        None => {
            host!("kernel32.dll", "GetFileAttributesA": extern "system" fn(*const c_char) -> u32)(
                path,
            )
        }
    }
}

pub extern "system" fn CreateDirectoryW(path: *const u16, security: *const c_void) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "CreateDirectoryW": extern "system" fn(*const u16, *const c_void) -> i32)(
        p.ptr(),
        security,
    )
}

pub extern "system" fn GetFileAttributesExW(
    path: *const u16,
    level: i32,
    info: *mut c_void,
) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "GetFileAttributesExW": extern "system" fn(*const u16, i32, *mut c_void) -> i32)(
        p.ptr(),
        level,
        info,
    )
}

pub extern "system" fn GetFileAttributesW(path: *const u16) -> u32 {
    let p = wide(path);
    host!("kernel32.dll", "GetFileAttributesW": extern "system" fn(*const u16) -> u32)(p.ptr())
}

pub extern "system" fn GetDiskFreeSpaceExW(
    path: *const u16,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> i32 {
    let p = wide(path);
    host!("kernel32.dll", "GetDiskFreeSpaceExW": extern "system" fn(*const u16, *mut u64, *mut u64, *mut u64) -> i32)(
        p.ptr(),
        available,
        total,
        free,
    )
}

/// Wants a volume root: a virtual drive answers for the host volume its
/// folder is on.
pub extern "system" fn GetDiskFreeSpaceW(
    root: *const u16,
    sectors_per_cluster: *mut u32,
    bytes_per_sector: *mut u32,
    free_clusters: *mut u32,
    clusters: *mut u32,
) -> i32 {
    let mut p = wide(root);
    if let Some(host) = &mut p.1
        && let [letter, colon, sep, ..] = host[..]
        && colon == u16::from(b':')
        && SEPARATORS.contains(&sep)
    {
        *host = vec![letter, colon, sep, 0];
    }
    host!("kernel32.dll", "GetDiskFreeSpaceW": extern "system" fn(*const u16, *mut u32, *mut u32, *mut u32, *mut u32) -> i32)(
        p.ptr(),
        sectors_per_cluster,
        bytes_per_sector,
        free_clusters,
        clusters,
    )
}

pub extern "system" fn FindFirstFileW(path: *const u16, data: *mut c_void) -> Handle {
    let p = wide(path);
    host!("kernel32.dll", "FindFirstFileW": extern "system" fn(*const u16, *mut c_void) -> Handle)(
        p.ptr(),
        data,
    )
}

pub extern "system" fn FindFirstFileExW(
    path: *const u16,
    level: i32,
    data: *mut c_void,
    search: i32,
    filter: *mut c_void,
    flags: u32,
) -> Handle {
    let p = wide(path);
    host!("kernel32.dll", "FindFirstFileExW": extern "system" fn(*const u16, i32, *mut c_void, i32, *mut c_void, u32) -> Handle)(
        p.ptr(),
        level,
        data,
        search,
        filter,
        flags,
    )
}

pub extern "system" fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32 {
    let (from, to) = (wide(from), wide(to));
    host!("kernel32.dll", "MoveFileExW": extern "system" fn(*const u16, *const u16, u32) -> i32)(
        from.ptr(),
        to.ptr(),
        flags,
    )
}

pub extern "system" fn SetCurrentDirectoryA(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("kernel32.dll", "SetCurrentDirectoryW": extern "system" fn(*const u16) -> i32)(
                p.as_ptr(),
            )
        }
        None => {
            host!("kernel32.dll", "SetCurrentDirectoryA": extern "system" fn(*const c_char) -> i32)(
                path,
            )
        }
    }
}

// The C runtime (ucrtbase, which the title's CRT imports bind to).

pub extern "C" fn _wfopen(path: *const u16, mode: *const u16) -> File {
    let p = wide(path);
    host!("ucrtbase.dll", "_wfopen": extern "C" fn(*const u16, *const u16) -> File)(p.ptr(), mode)
}

pub extern "C" fn _wfopen_s(out: *mut File, path: *const u16, mode: *const u16) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wfopen_s": extern "C" fn(*mut File, *const u16, *const u16) -> i32)(
        out,
        p.ptr(),
        mode,
    )
}

pub extern "C" fn _wfsopen(path: *const u16, mode: *const u16, share: i32) -> File {
    let p = wide(path);
    host!("ucrtbase.dll", "_wfsopen": extern "C" fn(*const u16, *const u16, i32) -> File)(
        p.ptr(),
        mode,
        share,
    )
}

// Kernel reads into title memory. The GPU side leaves blocks of title GPU
// buffers read-only to see the title's next write, and the kernel's writes
// fail there instead of faulting into its handler; the title's
// synchronous reads (title+0x313fc0) read straight into 4 KiB-aligned
// destinations and retry a failed `ReadFile` forever. So the destination
// is opened first. A block guarded again before the kernel writes it (the
// guard over all the views of a page protects other views from other
// threads) fails that `ReadFile`, and the title's retry opens it again;
// `fread` has no such retry and reads beside instead (see there).

pub extern "system" fn ReadFile(
    file: *mut c_void,
    buffer: *mut u8,
    len: u32,
    read: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GetLastError, SetLastError};
    let read_fn = host!("kernel32.dll", "ReadFile": extern "system" fn(*mut c_void, *mut u8, u32, *mut u32, *mut c_void) -> i32);
    // Opened before the read; the consumers of the bytes are told once they
    // are in, whether the read succeeded or failed (part may be written).
    larp_gpu::kernel_write_begins(buffer as usize, len as usize);
    let mut active = active_handle_for(file);
    let (mut done, mut error) = {
        // The kernel's write into a page that is not mapped fails the read
        // with no fault a handler could wait out: no change of the runtime's
        // takes a view under these bytes away meanwhile (a view is taken
        // away whole and mapped again to change one page of it, `xmem.rs`).
        // A read that completes later (overlapped) is not held.
        let _held = larp_gpu::title_memory_reading(buffer as usize, len as usize);
        let done = read_fn(active, buffer, len, read, overlapped);
        // SAFETY: plain call.
        (done, unsafe { GetLastError() })
    };
    // If a read-only virtual-drive handle failed because the underlying USB/NVMe
    // volume momentarily disconnected, wait for reconnect and retry on a shadow handle.
    if done == 0 && is_device_disconnect_code(error) && maybe_tracked(file) {
        let sync_seek = overlapped.is_null();
        if let Some(fresh) = recover_tracked_handle(file, active, sync_seek) {
            active = fresh;
            let _held = larp_gpu::title_memory_reading(buffer as usize, len as usize);
            done = read_fn(active, buffer, len, read, overlapped);
            // SAFETY: plain call.
            error = unsafe { GetLastError() };
        }
    }
    if done != 0 && overlapped.is_null() && maybe_tracked(file) {
        let queried = query_file_offset(active);
        let fallback_delta = if read.is_null() {
            0
        } else {
            // SAFETY: caller provided writable `read` out-pointer and `ReadFile` succeeded.
            u64::from(unsafe { *read })
        };
        let mut map = readonly_map().write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&(file as usize)) {
            entry.offset = queried.unwrap_or_else(|| entry.offset.saturating_add(fallback_delta));
        }
    }
    // An overlapped read still under way gets its bytes later, and nothing
    // here sees it end: its consumers are told now, before the bytes are in.
    // The title's callers read synchronously, so any such read says that
    // premise is wrong (said with their count, at each power of two).
    if done == 0 && error == ERROR_IO_PENDING {
        static PENDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = PENDING.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::warn!(
                n,
                len,
                buffer = format_args!("{:#x}", buffer as usize),
                "ReadFile: an overlapped read into title memory completes later; its consumers are told before its bytes are in"
            );
        }
    }
    larp_gpu::kernel_wrote(buffer as usize, len as usize);
    // The title reads the read's own error, not one of the telling's.
    // SAFETY: plain call.
    unsafe { SetLastError(error) };
    done
}

pub extern "system" fn SetFilePointerEx(
    file: Handle,
    distance: i64,
    new_ptr: *mut i64,
    method: u32,
) -> i32 {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    let f = host!("kernel32.dll", "SetFilePointerEx": extern "system" fn(Handle, i64, *mut i64, u32) -> i32);
    if !maybe_tracked(file) {
        return f(file, distance, new_ptr, method);
    }
    let active = active_handle_for(file);
    let mut landed = 0i64;
    let out = if new_ptr.is_null() { &mut landed } else { new_ptr };
    let mut ok = f(active, distance, out, method);
    if ok == 0 {
        // SAFETY: plain call right after failed SetFilePointerEx.
        let err = unsafe { GetLastError() };
        if is_device_disconnect_code(err)
            && let Some(fresh) = recover_tracked_handle(file, active, true)
        {
            ok = f(fresh, distance, out, method);
        } else {
            // SAFETY: preserve original error.
            unsafe { SetLastError(err) };
        }
    }
    if ok != 0 {
        // SAFETY: `out` is valid and written by successful `SetFilePointerEx`.
        let pos = unsafe { *out }.max(0) as u64;
        let mut map = readonly_map().write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&(file as usize)) {
            entry.offset = pos;
        }
    }
    ok
}

pub extern "system" fn SetFilePointer(
    file: Handle,
    distance_low: i32,
    distance_high: *mut i32,
    method: u32,
) -> u32 {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    const INVALID_SET_FILE_POINTER: u32 = u32::MAX;
    let f = host!("kernel32.dll", "SetFilePointer": extern "system" fn(Handle, i32, *mut i32, u32) -> u32);
    if !maybe_tracked(file) {
        return f(file, distance_low, distance_high, method);
    }
    let mut active = active_handle_for(file);
    let mut high_in = if distance_high.is_null() {
        0
    } else {
        // SAFETY: caller supplied `distance_high`.
        unsafe { *distance_high }
    };
    let mut low = f(active, distance_low, distance_high, method);
    // SAFETY: plain call.
    let mut err = unsafe { GetLastError() };
    if low == INVALID_SET_FILE_POINTER && err != 0 && is_device_disconnect_code(err) {
        if let Some(fresh) = recover_tracked_handle(file, active, true) {
            active = fresh;
            if !distance_high.is_null() {
                // SAFETY: restore caller's input high dword before retry.
                unsafe { *distance_high = high_in };
            }
            low = f(active, distance_low, distance_high, method);
            // SAFETY: plain call.
            err = unsafe { GetLastError() };
        } else {
            // SAFETY: preserve error.
            unsafe { SetLastError(err) };
        }
    }
    if low != INVALID_SET_FILE_POINTER || err == 0 {
        let pos = if !distance_high.is_null() {
            // SAFETY: updated by successful SetFilePointer.
            high_in = unsafe { *distance_high };
            (u64::from(high_in as u32) << 32) | u64::from(low)
        } else {
            // Query full 64-bit position so >4 GiB files never truncate when `distance_high` is null.
            let pos = query_file_offset(active).unwrap_or_else(|| u64::from(low));
            // SAFETY: restore caller-visible last error (`NO_ERROR` on success).
            unsafe { SetLastError(err) };
            pos
        };
        let mut map = readonly_map().write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&(file as usize)) {
            entry.offset = pos;
        }
    }
    low
}

pub extern "system" fn GetFileSizeEx(file: Handle, size: *mut i64) -> i32 {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    let f = host!("kernel32.dll", "GetFileSizeEx": extern "system" fn(Handle, *mut i64) -> i32);
    let active = active_handle_for(file);
    let ok = f(active, size);
    if ok == 0 && maybe_tracked(file) {
        // SAFETY: plain call.
        let err = unsafe { GetLastError() };
        if is_device_disconnect_code(err)
            && let Some(fresh) = recover_tracked_handle(file, active, true)
        {
            return f(fresh, size);
        }
        // SAFETY: preserve error.
        unsafe { SetLastError(err) };
    }
    ok
}

pub extern "system" fn GetFileSize(file: Handle, high: *mut u32) -> u32 {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    const INVALID_FILE_SIZE: u32 = u32::MAX;
    let f = host!("kernel32.dll", "GetFileSize": extern "system" fn(Handle, *mut u32) -> u32);
    let active = active_handle_for(file);
    let low = f(active, high);
    if low == INVALID_FILE_SIZE && maybe_tracked(file) {
        // SAFETY: plain call.
        let err = unsafe { GetLastError() };
        if err != 0
            && is_device_disconnect_code(err)
            && let Some(fresh) = recover_tracked_handle(file, active, true)
        {
            return f(fresh, high);
        }
        // SAFETY: preserve error.
        unsafe { SetLastError(err) };
    }
    low
}

pub extern "system" fn CloseHandle(handle: Handle) -> i32 {
    let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(Handle) -> i32);
    if maybe_tracked(handle) {
        let key = handle as usize;
        // Avoid taking the exclusive write lock on bloom-bucket collisions for unrelated handles.
        let present = readonly_map()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key);
        if present {
            let shadow_to_close = {
                let mut map = readonly_map().write().unwrap_or_else(|e| e.into_inner());
                map.remove(&key).and_then(|entry| {
                    TRACKED_BUCKETS[handle_bucket(key)].fetch_sub(1, Ordering::AcqRel);
                    if let Some(shadow) = entry.shadow {
                        RECOVERED_SHADOWS.fetch_sub(1, Ordering::AcqRel);
                        Some(shadow)
                    } else {
                        None
                    }
                })
            };
            if let Some(shadow) = shadow_to_close {
                close(shadow as Handle);
            }
        }
    }
    close(handle)
}

/// The host CRT reads large requests straight into the caller's buffer
/// through the kernel, whose write fails on a guarded block instead of
/// faulting into the guard. So the bytes are read beside, a chunk at a time
/// (a caller may ask for far more than the file holds), and copied in from
/// user mode, where a guarded block faults into the guard like the title's
/// own writes. Returns the items read, as the CRT does; the bytes of a
/// partial last item are copied too, as the CRT leaves them.
pub extern "C" fn fread(buffer: *mut u8, size: usize, count: usize, stream: File) -> usize {
    let read = host!("ucrtbase.dll", "fread": extern "C" fn(*mut u8, usize, usize, File) -> usize);
    let total = size.saturating_mul(count);
    if buffer.is_null() || total == 0 {
        // The CRT's own checks and answer (EINVAL, or nothing to read).
        return read(buffer, size, count, stream);
    }
    const CHUNK: usize = 1 << 20;
    thread_local! {
        static BESIDE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let cap = total.min(CHUNK);
    let read_into = |beside: &mut Vec<u8>| {
        if beside.len() < cap {
            if beside.capacity() < cap {
                let extra = cap - beside.len();
                beside.reserve_exact(extra);
            }
            beside.resize(cap, 0);
        }
        let mut done = 0;
        while done < total {
            let want = (total - done).min(CHUNK);
            let n = read(beside.as_mut_ptr(), 1, want, stream);
            if n > 0 {
                // Opened before the copy; the consumers are told once the bytes
                // are in.
                larp_gpu::kernel_write_begins(buffer as usize + done, n);
                // SAFETY: the caller's buffer holds `size * count` bytes, and
                // `done + n` is at most that.
                unsafe { std::ptr::copy_nonoverlapping(beside.as_ptr(), buffer.add(done), n) };
                larp_gpu::kernel_wrote(buffer as usize + done, n);
                done += n;
            }
            if n < want {
                break;
            }
        }
        if beside.capacity() > CHUNK {
            beside.clear();
            beside.shrink_to(CHUNK);
        }
        done / size
    };
    BESIDE
        .try_with(|cell| match cell.try_borrow_mut() {
            Ok(mut beside) => read_into(&mut beside),
            Err(_) => read_into(&mut vec![0u8; cap]),
        })
        .unwrap_or_else(|_| read_into(&mut vec![0u8; cap]))
}

pub extern "C" fn fopen(path: *const c_char, mode: *const c_char) -> File {
    match narrow(path) {
        Some(p) => host!("ucrtbase.dll", "_wfopen": extern "C" fn(*const u16, *const u16) -> File)(
            p.as_ptr(),
            widen(mode).as_ptr(),
        ),
        None => {
            host!("ucrtbase.dll", "fopen": extern "C" fn(*const c_char, *const c_char) -> File)(
                path, mode,
            )
        }
    }
}

pub extern "C" fn fopen_s(out: *mut File, path: *const c_char, mode: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("ucrtbase.dll", "_wfopen_s": extern "C" fn(*mut File, *const u16, *const u16) -> i32)(
                out,
                p.as_ptr(),
                widen(mode).as_ptr(),
            )
        }
        None => {
            host!("ucrtbase.dll", "fopen_s": extern "C" fn(*mut File, *const c_char, *const c_char) -> i32)(
                out, path, mode,
            )
        }
    }
}

/// `_open(path, flags[, mode])` is variadic; on x64 the optional integer
/// travels in the same register either way, so it is passed on as is.
pub extern "C" fn _open(path: *const c_char, flags: i32, mode: i32) -> i32 {
    match narrow(path) {
        Some(p) => host!("ucrtbase.dll", "_wopen": extern "C" fn(*const u16, i32, i32) -> i32)(
            p.as_ptr(),
            flags,
            mode,
        ),
        None => host!("ucrtbase.dll", "_open": extern "C" fn(*const c_char, i32, i32) -> i32)(
            path, flags, mode,
        ),
    }
}

/// See [`_open`]; used by libHttpClient.
pub extern "C" fn _wopen(path: *const u16, flags: i32, mode: i32) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wopen": extern "C" fn(*const u16, i32, i32) -> i32)(
        p.ptr(),
        flags,
        mode,
    )
}

pub extern "C" fn _wstat64(path: *const u16, stat: *mut c_void) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wstat64": extern "C" fn(*const u16, *mut c_void) -> i32)(p.ptr(), stat)
}

pub extern "C" fn _stat64i32(path: *const c_char, stat: *mut c_void) -> i32 {
    match narrow(path) {
        Some(p) => {
            host!("ucrtbase.dll", "_wstat64i32": extern "C" fn(*const u16, *mut c_void) -> i32)(
                p.as_ptr(),
                stat,
            )
        }
        None => {
            host!("ucrtbase.dll", "_stat64i32": extern "C" fn(*const c_char, *mut c_void) -> i32)(
                path, stat,
            )
        }
    }
}

pub extern "C" fn remove(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => host!("ucrtbase.dll", "_wremove": extern "C" fn(*const u16) -> i32)(p.as_ptr()),
        None => host!("ucrtbase.dll", "remove": extern "C" fn(*const c_char) -> i32)(path),
    }
}

pub extern "C" fn _wchmod(path: *const u16, mode: i32) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wchmod": extern "C" fn(*const u16, i32) -> i32)(p.ptr(), mode)
}

pub extern "C" fn _wutime64(path: *const u16, times: *mut c_void) -> i32 {
    let p = wide(path);
    host!("ucrtbase.dll", "_wutime64": extern "C" fn(*const u16, *mut c_void) -> i32)(
        p.ptr(),
        times,
    )
}

// The C++ library: `std::basic_filebuf::open` goes through `_Fiopen`.

const FIOPEN: &str = "?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z";
const FIOPEN_WIDE: &str = "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z";

/// `_Fiopen(const wchar_t* path, ios_base::openmode, int protection)`.
extern "C" fn fiopen_wide(path: *const u16, mode: i32, protection: i32) -> File {
    let p = wide(path);
    host!("msvcp140.dll", "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z": extern "C" fn(*const u16, i32, i32) -> File)(
        p.ptr(),
        mode,
        protection,
    )
}

/// `_Fiopen(const char* path, ios_base::openmode, int protection)`.
extern "C" fn fiopen(path: *const c_char, mode: i32, protection: i32) -> File {
    match narrow(path) {
        Some(p) => {
            host!("msvcp140.dll", "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z": extern "C" fn(*const u16, i32, i32) -> File)(
                p.as_ptr(),
                mode,
                protection,
            )
        }
        None => {
            host!("msvcp140.dll", "?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z": extern "C" fn(*const c_char, i32, i32) -> File)(
                path, mode, protection,
            )
        }
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "files",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-file-*",
            "api-ms-win-core-handle-*",
            "api-ms-win-core-processenvironment-*",
            "ucrtbase.dll",
            "api-ms-win-crt-stdio-*",
            "api-ms-win-crt-filesystem-*",
            "api-ms-win-crt-time-*",
            "msvcp140.dll",
        ],
        exports: vec![
            hle_export!(ReadFile),
            hle_export!(SetFilePointerEx),
            hle_export!(SetFilePointer),
            hle_export!(GetFileSizeEx),
            hle_export!(GetFileSize),
            hle_export!(CloseHandle),
            hle_export!(fread),
            hle_export!(CreateFileW),
            hle_export!(CreateFileA),
            hle_export!(CreateFile2),
            hle_export!(DeleteFileA),
            hle_export!(DeleteFileW),
            hle_export!(RemoveDirectoryW),
            hle_export!(SetFileAttributesW),
            hle_export!(GetFileAttributesA),
            hle_export!(CreateDirectoryW),
            hle_export!(GetFileAttributesW),
            hle_export!(GetFileAttributesExW),
            hle_export!(GetDiskFreeSpaceExW),
            hle_export!(GetDiskFreeSpaceW),
            hle_export!(FindFirstFileW),
            hle_export!(FindFirstFileExW),
            hle_export!(MoveFileExW),
            hle_export!(SetCurrentDirectoryA),
            hle_export!(_wfopen),
            hle_export!(_wfopen_s),
            hle_export!(_wfsopen),
            hle_export!(fopen),
            hle_export!(fopen_s),
            hle_export!(_open),
            hle_export!(_wopen),
            hle_export!(_wstat64),
            hle_export!(_stat64i32),
            hle_export!(remove),
            hle_export!(_wchmod),
            hle_export!(_wutime64),
            HleExport {
                name: FIOPEN,
                address: fiopen as *const () as usize,
            },
            HleExport {
                name: FIOPEN_WIDE,
                address: fiopen_wide as *const () as usize,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_path(root: &str, prefix: &[u16], tail: &str, expected: &str) {
        let root = root_wide(Path::new(root));
        let tail: Vec<_> = tail.encode_utf16().collect();
        let actual = mounted_path(prefix, &root, &tail);
        assert_eq!(String::from_utf16(&actual).unwrap(), format!("{expected}\0"));
    }

    #[test]
    fn drive_root_supplies_its_own_separator() {
        for tail in [r"\dir/name", "/dir/name", "dir/name"] {
            check_path(r"D:\", &VERBATIM, tail, r"\\?\D:\dir\name");
            check_path(r"D:\", &[], tail, r"D:\dir\name");
        }
        check_path(r"D:\", &VERBATIM, "", r"\\?\D:\");
        check_path(r"D:\", &[], "", r"D:\");
        for tail in [r"\name", "name"] {
            check_path(r"D:\game", &VERBATIM, tail, r"\\?\D:\game\name");
            check_path(r"D:\game", &[], tail, r"D:\game\name");
        }
        check_path(r"D:\game", &[], "", r"D:\game\");
    }

    #[test]
    fn a_tail_never_climbs_above_the_mount_root() {
        for tail in [r"\a\..\..\..\b", r"..\..\b", r"/a/./..//b"] {
            check_path(r"D:\game", &[], tail, r"D:\game\b");
            check_path(r"D:\game", &VERBATIM, tail, r"\\?\D:\game\b");
            check_path(r"D:\", &[], tail, r"D:\b");
        }
        check_path(r"D:\game", &[], r"\..\..", r"D:\game");
        check_path(r"D:\game", &[], r"\a\..\", r"D:\game\");
        check_path(r"D:\game", &[], "/a/./b/", r"D:\game\a\b\");
        check_path(r"\\?\D:\", &VERBATIM, "/../", r"\\?\D:\");
    }

    #[test]
    fn unc_and_long_paths_normalize_the_same_tail_once() {
        let root = r"\\server\share\game";
        check_path(root, &[], r"..\a/./b/", r"\\server\share\game\a\b\");
        check_path(root, &VERBATIM, r"..\a/./b/", r"\\?\UNC\server\share\game\a\b\");
        let long = format!("{}../../last/", "a/../".repeat(60));
        check_path(root, &[], &long, r"\\?\UNC\server\share\game\last\");
        check_path(r"\\?\UNC\server\share\game", &VERBATIM, &long, r"\\?\UNC\server\share\game\last\");
        check_path(r"D:\", &[], &long, r"\\?\D:\last\");
    }

    #[test]
    fn overlong_paths_are_passed_through() {
        let mut wide_path = vec![u16::from(b'x'); PATH_CAP];
        wide_path.push(0);
        assert_eq!(wide(wide_path.as_ptr()).ptr(), wide_path.as_ptr());
        let mut ansi = vec![b'x'; PATH_CAP];
        ansi.push(0);
        assert_eq!(narrow(ansi.as_ptr().cast()), None);
    }

    #[test]
    fn drive_root_names_the_same_file_across_the_long_path_threshold() {
        let relative = "a".repeat(LONG - r"D:\game\".len());
        check_path(r"D:\game", &[], &relative, &format!(r"\\?\D:\game\{relative}"));
        // A leading separator takes root.len() + tail.len() from LONG - 1
        // to LONG. Only the latter needs a verbatim prefix.
        let name = "a".repeat(LONG - 1 - r"D:\dir/".len());
        check_path(r"D:\", &[], &format!("dir/{name}"), &format!(r"D:\dir\{name}"));
        check_path(r"D:\", &[], &format!(r"\dir/{name}"), &format!(r"\\?\D:\dir\{name}"));
    }
}
