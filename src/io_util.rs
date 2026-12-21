use anyhow::{Context, Result};
use std::io::{Error, ErrorKind, IoSlice};
use std::path::Path;
use tokio::io::AsyncWriteExt;

async fn write_all_retry_interrupted_counting<W>(
    writer: &mut W,
    mut buf: &[u8],
) -> std::result::Result<usize, (usize, Error)>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let total = buf.len();
    let mut written = 0usize;
    while !buf.is_empty() {
        match writer.write(buf).await {
            Ok(0) => {
                return Err((
                    written,
                    Error::new(ErrorKind::WriteZero, "failed to write whole buffer"),
                ));
            }
            Ok(n) => {
                written += n;
                buf = &buf[n..];
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err((written, err)),
        }
    }
    Ok(total)
}

pub async fn write_all_vectored_counting<W>(
    writer: &mut W,
    slices: &mut [IoSlice<'_>],
) -> std::result::Result<usize, (usize, Error)>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    if slices.is_empty() {
        return Ok(0);
    }
    if slices.len() == 1 {
        return write_all_retry_interrupted_counting(writer, &slices[0]).await;
    }
    if !writer.is_write_vectored() {
        let mut total_written = 0usize;
        for slice in slices.iter() {
            if !slice.is_empty() {
                match write_all_retry_interrupted_counting(writer, slice).await {
                    Ok(n) => total_written += n,
                    Err((n, err)) => return Err((total_written + n, err)),
                }
            }
        }
        return Ok(total_written);
    }

    let mut total_written = 0usize;
    let mut remaining = slices;
    while !remaining.is_empty() {
        while let Some(first) = remaining.first() {
            if first.is_empty() {
                remaining = &mut remaining[1..];
            } else {
                break;
            }
        }
        if remaining.is_empty() {
            break;
        }
        match writer.write_vectored(remaining).await {
            Ok(0) => {
                return Err((
                    total_written,
                    Error::new(ErrorKind::WriteZero, "failed to write buffers"),
                ));
            }
            Ok(written) => {
                total_written += written;
                IoSlice::advance_slices(&mut remaining, written);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err((total_written, err)),
        }
    }

    Ok(total_written)
}

pub async fn write_all_vectored<W>(
    writer: &mut W,
    slices: &mut [IoSlice<'_>],
) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    write_all_vectored_counting(writer, slices)
        .await
        .map(|_| ())
        .map_err(|(_, err)| err)
}

pub(crate) fn atomic_replace_file(tmp_path: &Path, path: &Path) -> Result<()> {
    platform::atomic_replace_file(tmp_path, path)
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    pub(super) fn atomic_replace_file(tmp_path: &Path, path: &Path) -> Result<()> {
        let tmp_wide = wide_path(tmp_path);
        let path_wide = wide_path(path);

        // SAFETY: both buffers are valid, null-terminated UTF-16 strings and live
        // for the duration of the call.
        let ok = unsafe {
            MoveFileExW(
                tmp_wide.as_ptr(),
                path_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };

        if ok == 0 {
            Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "Failed to atomically replace {} with {}",
                    path.display(),
                    tmp_path.display()
                )
            })
        } else {
            Ok(())
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::fs;

    pub(super) fn atomic_replace_file(tmp_path: &Path, path: &Path) -> Result<()> {
        fs::rename(tmp_path, path).with_context(|| {
            format!(
                "Failed to atomically replace {} with {}",
                path.display(),
                tmp_path.display()
            )
        })
    }
}
