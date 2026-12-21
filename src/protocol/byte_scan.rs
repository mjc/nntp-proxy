//! Fast byte scanning for short NNTP command, status, and header lines.
//!
//! `memchr 2.8` dispatches every `memchr`/`memchr2` call through a runtime
//! IFUNC slot (even with `-C target-cpu=native`) and uses a scalar byte loop
//! below 16 bytes. For the short lines that dominate NNTP request parsing and
//! header/status scanning, inline overlapping SIMD avoids that dispatch while
//! delegating long non-matching tails to `memchr`'s unrolled aligned loop.

/// Byte length at or above which `find_byte` delegates the unexamined tail to
/// `memchr::memchr`.
///
/// Baseline x86-64 builds run SSE2 (16 B/iter) here while `memchr` dispatches
/// to AVX2 at runtime, so SSE2 hands off earlier than static AVX2 builds.
#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
const MEMCHR_CUTOFF: usize = 256;
#[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
const MEMCHR_CUTOFF: usize = 128;

/// Scan an NNTP command line body (without trailing CRLF) in a single pass.
///
/// Returns `None` if `bytes` contains an embedded `\r` or `\0`. Otherwise
/// returns `Some(split)` with the index of the first ASCII space or tab, or
/// `bytes.len()` when no whitespace separator is present.
#[inline]
#[must_use]
pub(crate) fn scan_command_line(bytes: &[u8]) -> Option<usize> {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        // SAFETY: Compiled with static AVX2 support on x86_64.
        unsafe { scan_command_line_avx2(bytes) }
    }
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    {
        // SAFETY: SSE2 is baseline on x86_64.
        unsafe { scan_command_line_sse2(bytes) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_command_line_swar(bytes)
    }
}

/// Find the first occurrence of `needle` in `bytes`.
///
/// Checks a short SIMD prefix before delegating slices of at least
/// [`MEMCHR_CUTOFF`] bytes to `memchr::memchr`, keeping NNTP status lines and
/// pipelined commands inside large read buffers off the IFUNC dispatch path
/// without losing throughput on long misses.
#[inline]
#[must_use]
pub(crate) fn find_byte(needle: u8, bytes: &[u8]) -> Option<usize> {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        // SAFETY: Compiled with static AVX2 support on x86_64.
        unsafe { find_byte_avx2(needle, bytes) }
    }
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    {
        // SAFETY: SSE2 is baseline on x86_64.
        unsafe { find_byte_sse2(needle, bytes) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        find_byte_swar(needle, bytes)
    }
}

/// Find the first `\n` byte in `bytes`.
#[inline]
#[must_use]
pub(crate) fn find_lf(bytes: &[u8]) -> Option<usize> {
    find_byte(b'\n', bytes)
}

#[inline]
const fn swar_has_zero(word: u64) -> u64 {
    word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080
}

#[inline]
const fn splat_u64(byte: u8) -> u64 {
    u64::from_ne_bytes([byte; 8])
}

#[inline]
fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(buf)
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn find_byte_swar_tail(needle: u8, bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    if len >= 8 {
        let pat = splat_u64(needle);
        let first = swar_has_zero(read_u64_le(bytes, 0) ^ pat);
        if first != 0 {
            return Some((first.trailing_zeros() >> 3) as usize);
        }
        let last = len - 8;
        let tail = swar_has_zero(read_u64_le(bytes, last) ^ pat);
        if tail != 0 {
            return Some(last + (tail.trailing_zeros() >> 3) as usize);
        }
        return None;
    }
    bytes.iter().position(|&b| b == needle)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn find_byte_swar(needle: u8, bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    if len >= MEMCHR_CUTOFF {
        return memchr::memchr(needle, bytes);
    }
    if len >= 8 {
        let pat = splat_u64(needle);
        let last = len - 8;
        let mut i = 0;
        while i < last {
            let mask = swar_has_zero(read_u64_le(bytes, i) ^ pat);
            if mask != 0 {
                return Some(i + (mask.trailing_zeros() >> 3) as usize);
            }
            i += 8;
        }
        let mask = swar_has_zero(read_u64_le(bytes, last) ^ pat);
        if mask != 0 {
            return Some(last + (mask.trailing_zeros() >> 3) as usize);
        }
        return None;
    }
    bytes.iter().position(|&b| b == needle)
}

#[inline]
fn scan_command_line_tail(bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    if len >= 8 {
        let w0 = read_u64_le(bytes, 0);
        let w1 = read_u64_le(bytes, len - 8);
        let bad = swar_has_zero(w0)
            | swar_has_zero(w0 ^ splat_u64(b'\r'))
            | swar_has_zero(w1)
            | swar_has_zero(w1 ^ splat_u64(b'\r'));
        if bad != 0 {
            return None;
        }
        let ws0 = swar_has_zero(w0 ^ splat_u64(b' ')) | swar_has_zero(w0 ^ splat_u64(b'\t'));
        if ws0 != 0 {
            return Some((ws0.trailing_zeros() >> 3) as usize);
        }
        let ws1 = swar_has_zero(w1 ^ splat_u64(b' ')) | swar_has_zero(w1 ^ splat_u64(b'\t'));
        if ws1 != 0 {
            return Some((len - 8) + (ws1.trailing_zeros() >> 3) as usize);
        }
        return Some(len);
    }

    let mut bad = false;
    let mut split = len;
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        bad |= (b == b'\r') | (b == b'\0');
        if split == len && ((b == b' ') | (b == b'\t')) {
            split = i;
        }
        i += 1;
    }
    (!bad).then_some(split)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn scan_command_line_swar(bytes: &[u8]) -> Option<usize> {
    const CR: u64 = splat_u64(b'\r');
    const SP: u64 = splat_u64(b' ');
    const TAB: u64 = splat_u64(b'\t');

    let len = bytes.len();
    if len < 16 {
        return scan_command_line_tail(bytes);
    }

    let last = len - 8;
    let mut bad = 0u64;
    let mut split = len;
    let mut i = 0;
    while i < last {
        let w = read_u64_le(bytes, i);
        bad |= swar_has_zero(w) | swar_has_zero(w ^ CR);
        if split == len {
            let ws = swar_has_zero(w ^ SP) | swar_has_zero(w ^ TAB);
            if ws != 0 {
                split = i + (ws.trailing_zeros() >> 3) as usize;
            }
        }
        i += 8;
    }

    let wt = read_u64_le(bytes, last);
    bad |= swar_has_zero(wt) | swar_has_zero(wt ^ CR);
    if bad != 0 {
        return None;
    }
    if split == len {
        let ws = swar_has_zero(wt ^ SP) | swar_has_zero(wt ^ TAB);
        if ws != 0 {
            split = last + (ws.trailing_zeros() >> 3) as usize;
        }
    }
    Some(split)
}

/// Out-of-line tail handoff to `memchr::memchr` so the short-line SIMD paths
/// stay leaf-like without callee-saved spills in their prologue.
#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn find_byte_memchr_tail(needle: u8, bytes: &[u8], prefix: usize) -> Option<usize> {
    memchr::memchr(needle, &bytes[prefix..]).map(|pos| prefix + pos)
}

#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[inline(never)]
fn scan_command_line_memchr_fallback(bytes: &[u8]) -> Option<usize> {
    if memchr::memchr2(b'\r', b'\0', bytes).is_some() {
        return None;
    }
    Some(memchr::memchr2(b' ', b'\t', bytes).unwrap_or(bytes.len()))
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn find_byte_sse2(needle: u8, bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{_mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8};

    let len = bytes.len();
    if len < 16 {
        return find_byte_swar_tail(needle, bytes);
    }

    let ptr = bytes.as_ptr();
    // SAFETY: `len >= 16`, so unaligned 16-byte loads at offsets `<= len - 16` stay in bounds.
    unsafe {
        let target = _mm_set1_epi8(needle.cast_signed());
        if len >= MEMCHR_CUTOFF {
            let mut off = 0;
            while off < 64 {
                let mask =
                    _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(off).cast()), target))
                        .cast_unsigned();
                if mask != 0 {
                    return Some(off + mask.trailing_zeros() as usize);
                }
                off += 16;
            }
            return find_byte_memchr_tail(needle, bytes, 64);
        }

        let last = len - 16;
        let mut i = 0;
        while i < last {
            let v = _mm_loadu_si128(ptr.add(i).cast());
            let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(v, target)).cast_unsigned();
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += 16;
        }
        let vt = _mm_loadu_si128(ptr.add(last).cast());
        let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(vt, target)).cast_unsigned();
        if mask != 0 {
            return Some(last + mask.trailing_zeros() as usize);
        }
        None
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
#[inline]
unsafe fn find_byte_avx2(needle: u8, bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_set1_epi8,
    };

    let len = bytes.len();
    if len < 32 {
        // SAFETY: SSE2 is baseline on x86_64.
        return unsafe { find_byte_sse2(needle, bytes) };
    }

    let ptr = bytes.as_ptr();
    // SAFETY: `len >= 32`, so unaligned 32-byte loads at offsets `<= len - 32` stay in bounds.
    unsafe {
        let target = _mm256_set1_epi8(needle.cast_signed());
        if len >= MEMCHR_CUTOFF {
            let m0 =
                _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.cast()), target))
                    .cast_unsigned();
            if m0 != 0 {
                return Some(m0.trailing_zeros() as usize);
            }
            let m1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
                _mm256_loadu_si256(ptr.add(32).cast()),
                target,
            ))
            .cast_unsigned();
            if m1 != 0 {
                return Some(32 + m1.trailing_zeros() as usize);
            }
            return find_byte_memchr_tail(needle, bytes, 64);
        }

        let last = len - 32;
        let mut i = 0;
        while i < last {
            let v = _mm256_loadu_si256(ptr.add(i).cast());
            let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, target)).cast_unsigned();
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += 32;
        }
        let vt = _mm256_loadu_si256(ptr.add(last).cast());
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(vt, target)).cast_unsigned();
        if mask != 0 {
            return Some(last + mask.trailing_zeros() as usize);
        }
        None
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn scan_command_line_sse2(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
        _mm_setzero_si128,
    };

    let len = bytes.len();
    if len < 16 {
        return scan_command_line_tail(bytes);
    }
    // On baseline x86-64 builds without static AVX2, `memchr2` can still
    // dispatch to AVX2 at runtime and overtake 16-byte SSE2 on long lines.
    #[cfg(not(target_feature = "avx2"))]
    if len >= 256 {
        return scan_command_line_memchr_fallback(bytes);
    }

    let ptr = bytes.as_ptr();
    // SAFETY: `len >= 16`, so unaligned 16-byte loads at offsets `<= len - 16` stay in bounds.
    unsafe {
        let cr = _mm_set1_epi8(b'\r'.cast_signed());
        let nul = _mm_setzero_si128();
        let sp = _mm_set1_epi8(b' '.cast_signed());
        let tab = _mm_set1_epi8(b'\t'.cast_signed());
        let last = len - 16;

        let v0 = _mm_loadu_si128(ptr.cast());
        let mut bad = _mm_or_si128(_mm_cmpeq_epi8(v0, cr), _mm_cmpeq_epi8(v0, nul));
        let ws0 = _mm_movemask_epi8(_mm_or_si128(
            _mm_cmpeq_epi8(v0, sp),
            _mm_cmpeq_epi8(v0, tab),
        ))
        .cast_unsigned();

        // NNTP verbs are almost always <= 15 bytes, so split is typically in `v0`.
        if ws0 != 0 {
            let split = ws0.trailing_zeros() as usize;
            let mut i = 16;
            while i < last {
                let v = _mm_loadu_si128(ptr.add(i).cast());
                bad = _mm_or_si128(
                    bad,
                    _mm_or_si128(_mm_cmpeq_epi8(v, cr), _mm_cmpeq_epi8(v, nul)),
                );
                i += 16;
            }
            let vt = _mm_loadu_si128(ptr.add(last).cast());
            bad = _mm_or_si128(
                bad,
                _mm_or_si128(_mm_cmpeq_epi8(vt, cr), _mm_cmpeq_epi8(vt, nul)),
            );
            return (_mm_movemask_epi8(bad) == 0).then_some(split);
        }

        let mut split = len;
        let mut i = 16;
        while i < last {
            let v = _mm_loadu_si128(ptr.add(i).cast());
            bad = _mm_or_si128(
                bad,
                _mm_or_si128(_mm_cmpeq_epi8(v, cr), _mm_cmpeq_epi8(v, nul)),
            );
            if split == len {
                let ws =
                    _mm_movemask_epi8(_mm_or_si128(_mm_cmpeq_epi8(v, sp), _mm_cmpeq_epi8(v, tab)))
                        .cast_unsigned();
                if ws != 0 {
                    split = i + ws.trailing_zeros() as usize;
                }
            }
            i += 16;
        }
        let vt = _mm_loadu_si128(ptr.add(last).cast());
        bad = _mm_or_si128(
            bad,
            _mm_or_si128(_mm_cmpeq_epi8(vt, cr), _mm_cmpeq_epi8(vt, nul)),
        );
        if _mm_movemask_epi8(bad) != 0 {
            return None;
        }
        if split == len {
            let ws = _mm_movemask_epi8(_mm_or_si128(
                _mm_cmpeq_epi8(vt, sp),
                _mm_cmpeq_epi8(vt, tab),
            ))
            .cast_unsigned();
            if ws != 0 {
                split = last + ws.trailing_zeros() as usize;
            }
        }
        Some(split)
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
#[inline]
unsafe fn scan_command_line_avx2(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256,
        _mm256_set1_epi8, _mm256_setzero_si256,
    };

    let len = bytes.len();
    if len < 32 {
        // SAFETY: SSE2 is baseline on x86_64.
        return unsafe { scan_command_line_sse2(bytes) };
    }

    let ptr = bytes.as_ptr();
    // SAFETY: `len >= 32`, so unaligned 32-byte loads at offsets `<= len - 32` stay in bounds.
    unsafe {
        let cr = _mm256_set1_epi8(b'\r'.cast_signed());
        let nul = _mm256_setzero_si256();
        let sp = _mm256_set1_epi8(b' '.cast_signed());
        let tab = _mm256_set1_epi8(b'\t'.cast_signed());
        let last = len - 32;

        let v0 = _mm256_loadu_si256(ptr.cast());
        let mut bad = _mm256_or_si256(_mm256_cmpeq_epi8(v0, cr), _mm256_cmpeq_epi8(v0, nul));
        let ws0 = _mm256_movemask_epi8(_mm256_or_si256(
            _mm256_cmpeq_epi8(v0, sp),
            _mm256_cmpeq_epi8(v0, tab),
        ))
        .cast_unsigned();

        // NNTP verbs are almost always <= 31 bytes, so split is typically in `v0`.
        if ws0 != 0 {
            let split = ws0.trailing_zeros() as usize;
            let mut i = 32;
            while i < last {
                let v = _mm256_loadu_si256(ptr.add(i).cast());
                bad = _mm256_or_si256(
                    bad,
                    _mm256_or_si256(_mm256_cmpeq_epi8(v, cr), _mm256_cmpeq_epi8(v, nul)),
                );
                i += 32;
            }
            let vt = _mm256_loadu_si256(ptr.add(last).cast());
            bad = _mm256_or_si256(
                bad,
                _mm256_or_si256(_mm256_cmpeq_epi8(vt, cr), _mm256_cmpeq_epi8(vt, nul)),
            );
            return (_mm256_movemask_epi8(bad) == 0).then_some(split);
        }

        let mut split = len;
        let mut i = 32;
        while i < last {
            let v = _mm256_loadu_si256(ptr.add(i).cast());
            bad = _mm256_or_si256(
                bad,
                _mm256_or_si256(_mm256_cmpeq_epi8(v, cr), _mm256_cmpeq_epi8(v, nul)),
            );
            if split == len {
                let ws = _mm256_movemask_epi8(_mm256_or_si256(
                    _mm256_cmpeq_epi8(v, sp),
                    _mm256_cmpeq_epi8(v, tab),
                ))
                .cast_unsigned();
                if ws != 0 {
                    split = i + ws.trailing_zeros() as usize;
                }
            }
            i += 32;
        }
        let vt = _mm256_loadu_si256(ptr.add(last).cast());
        bad = _mm256_or_si256(
            bad,
            _mm256_or_si256(_mm256_cmpeq_epi8(vt, cr), _mm256_cmpeq_epi8(vt, nul)),
        );
        if _mm256_movemask_epi8(bad) != 0 {
            return None;
        }
        if split == len {
            let ws = _mm256_movemask_epi8(_mm256_or_si256(
                _mm256_cmpeq_epi8(vt, sp),
                _mm256_cmpeq_epi8(vt, tab),
            ))
            .cast_unsigned();
            if ws != 0 {
                split = last + ws.trailing_zeros() as usize;
            }
        }
        Some(split)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_scan_command_line(bytes: &[u8]) -> Option<usize> {
        if bytes.contains(&b'\r') || bytes.contains(&b'\0') {
            return None;
        }
        Some(
            bytes
                .iter()
                .position(|&b| b == b' ' || b == b'\t')
                .unwrap_or(bytes.len()),
        )
    }

    fn test_lengths() -> Vec<usize> {
        let mut lengths: Vec<usize> = (0..=96).collect();
        lengths.extend(127..=130);
        lengths.extend(255..=260);
        lengths.push(512);
        lengths
    }

    fn check_find_byte_impl(name: &str, f: fn(u8, &[u8]) -> Option<usize>) {
        // Test across multiple start alignments relative to 32-byte boundary.
        let mut backing = vec![b'x'; 512 + 64];
        for align in [0usize, 1, 7, 15, 16, 31] {
            for len in test_lengths() {
                let slice = &mut backing[align..align + len];
                slice.fill(b'x');
                for needle in [b'\n', b':', b' ', b'>', b'\0', 0xFF] {
                    assert_eq!(
                        f(needle, slice),
                        None,
                        "{name} miss len={len} align={align} needle={needle:#x}"
                    );
                    for pos in 0..len {
                        slice[pos] = needle;
                        assert_eq!(
                            f(needle, slice),
                            Some(pos),
                            "{name} single len={len} align={align} pos={pos} needle={needle:#x}"
                        );
                        // Also place a second match later to ensure the first is returned.
                        if pos + 1 < len {
                            slice[len - 1] = needle;
                            assert_eq!(
                                f(needle, slice),
                                Some(pos),
                                "{name} first-of-two len={len} align={align} pos={pos} needle={needle:#x}"
                            );
                            slice[len - 1] = b'x';
                        }
                        slice[pos] = b'x';
                    }
                }
            }
        }
    }

    fn check_scan_command_line_impl(name: &str, f: fn(&[u8]) -> Option<usize>) {
        let mut backing = vec![b'A'; 512 + 64];
        for align in [0usize, 1, 7, 15, 16, 31] {
            for len in test_lengths() {
                let slice = &mut backing[align..align + len];
                slice.fill(b'A');
                assert_eq!(f(slice), Some(len), "{name} plain len={len} align={align}");

                // Single bad byte (\r or \0) at every offset.
                for bad in *b"\r\0" {
                    for pos in 0..len {
                        slice[pos] = bad;
                        assert_eq!(
                            f(slice),
                            None,
                            "{name} bad={bad:#x} len={len} align={align} pos={pos}"
                        );
                        slice[pos] = b'A';
                    }
                }

                // Single whitespace (' ' or '\t') at every offset.
                for ws in *b" \t" {
                    for pos in 0..len {
                        slice[pos] = ws;
                        assert_eq!(
                            f(slice),
                            Some(pos),
                            "{name} ws={ws:#x} len={len} align={align} pos={pos}"
                        );
                        slice[pos] = b'A';
                    }
                }

                // Multiple whitespace combinations (first must win).
                if len >= 2 {
                    for &(w1, w2) in &[(b' ', b'\t'), (b'\t', b' '), (b' ', b' '), (b'\t', b'\t')] {
                        for p1 in [0, len / 3, len - 2] {
                            let p2 = len - 1;
                            if p1 >= p2 {
                                continue;
                            }
                            slice[p1] = w1;
                            slice[p2] = w2;
                            assert_eq!(
                                f(slice),
                                Some(p1),
                                "{name} multi-ws len={len} p1={p1} p2={p2}"
                            );
                            slice[p1] = b'A';
                            slice[p2] = b'A';
                        }
                    }

                    // Whitespace + bad byte in both orders must always return None.
                    for &ws in b" \t" {
                        for &bad in b"\r\0" {
                            for (ws_pos, bad_pos) in
                                [(0, len - 1), (len - 1, 0), (len / 4, (len * 3) / 4)]
                            {
                                if ws_pos == bad_pos {
                                    continue;
                                }
                                slice[ws_pos] = ws;
                                slice[bad_pos] = bad;
                                assert_eq!(
                                    f(slice),
                                    None,
                                    "{name} ws+bad len={len} ws_pos={ws_pos} bad_pos={bad_pos}"
                                );
                                slice[ws_pos] = b'A';
                                slice[bad_pos] = b'A';
                            }
                        }
                    }
                }

                // High bytes and bytes adjacent to targets must not false-match.
                for byte in [
                    0x01u8, 0x08, 0x0a, 0x0c, 0x0e, 0x1f, 0x21, 0x7f, 0x80, 0xfe, 0xff,
                ] {
                    slice.fill(byte);
                    assert_eq!(
                        f(slice),
                        reference_scan_command_line(slice),
                        "{name} decoy={byte:#x} len={len} align={align}"
                    );
                }
                slice.fill(b'A');
            }
        }
    }

    #[test]
    fn find_byte_matches_reference_across_lengths_and_alignments() {
        check_find_byte_impl("find_byte", find_byte);
        #[cfg(target_arch = "x86_64")]
        check_find_byte_impl("find_byte_swar_tail", |n, b| {
            if b.len() < 16 {
                find_byte_swar_tail(n, b)
            } else {
                memchr::memchr(n, b)
            }
        });
        #[cfg(target_arch = "x86_64")]
        check_find_byte_impl("find_byte_sse2", |n, b| unsafe { find_byte_sse2(n, b) });
    }

    #[test]
    fn scan_command_line_matches_reference_across_lengths_and_alignments() {
        check_scan_command_line_impl("scan_command_line", scan_command_line);
        check_scan_command_line_impl("scan_command_line_tail", |b| {
            if b.len() < 16 {
                scan_command_line_tail(b)
            } else {
                reference_scan_command_line(b)
            }
        });
        #[cfg(target_arch = "x86_64")]
        check_scan_command_line_impl("scan_command_line_sse2", |b| unsafe {
            scan_command_line_sse2(b)
        });
    }

    #[test]
    fn find_byte_handles_long_buffers_with_early_and_late_matches() {
        let mut buf = vec![b'x'; 4096];
        assert_eq!(find_lf(&buf), None);
        for pos in [0, 15, 16, 31, 32, 47, 63, 64, 65, 255, 256, 2048, 4095] {
            buf[pos] = b'\n';
            assert_eq!(find_lf(&buf), Some(pos), "pos={pos}");
            buf[pos] = b'x';
        }
    }

    #[test]
    fn find_lf_matches_find_byte() {
        let samples: &[&[u8]] = &[
            b"",
            b"\n",
            b"DATE\r\n",
            b"ARTICLE <a@b.c>\r\n",
            b"220 0 <part123456.7890abcdef@news.example.com> article\r\n",
            b"no newline at all in this string",
        ];
        for sample in samples {
            assert_eq!(find_lf(sample), memchr::memchr(b'\n', sample));
        }
    }
}
