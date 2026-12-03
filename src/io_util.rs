use anyhow::{Context, Result};
use std::io::{Error, ErrorKind, IoSlice};
use std::path::Path;
use tokio::io::AsyncWriteExt;

async fn write_all_retry_interrupted<W>(writer: &mut W, mut buf: &[u8]) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    while !buf.is_empty() {
        match writer.write(buf).await {
            Ok(0) => {
                return Err(Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

pub async fn write_all_vectored<W>(
    writer: &mut W,
    slices: &mut [IoSlice<'_>],
) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    if slices.is_empty() {
        return Ok(());
    }
    if slices.len() == 1 {
        return write_all_retry_interrupted(writer, &slices[0]).await;
    }
    if !writer.is_write_vectored() {
        for slice in slices.iter() {
            if !slice.is_empty() {
                write_all_retry_interrupted(writer, slice).await?;
            }
        }
        return Ok(());
    }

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
                return Err(Error::new(ErrorKind::WriteZero, "failed to write buffers"));
            }
            Ok(written) => IoSlice::advance_slices(&mut remaining, written),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    Ok(())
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
