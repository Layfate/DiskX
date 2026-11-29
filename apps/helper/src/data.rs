//! Moving image bytes: import, digest, export, and WIM deployment.
//!
//! Every write path ends with a flush to the device, a buffer-cache drop, and
//! a digest read back from the device, so a reported digest describes what is
//! on storage rather than what passed through memory.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use diskora_storage::{ImportResult, PartitionLayout, SourceFormat, SyncResult};
use serde::Deserialize;

use crate::args;
use crate::cmd::{run, run_input, run_long};
use crate::error::{HelperError, HelperResult, Progress};

const CHUNK: usize = 4 * 1024 * 1024;
const REPORT_EVERY: u64 = 64 * 1024 * 1024;

fn io(what: &Path, err: &std::io::Error) -> HelperError {
    HelperError::io(what.display(), err)
}

/// Opens a block device for writing. `O_EXCL` on a block device fails while
/// anything else holds it (an LIO export, a mount), so a volume being written
/// here cannot be exported at the same time.
fn open_device_exclusive(dev: &Path) -> HelperResult<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_EXCL);
    }
    options.open(dev).map_err(|e| {
        if e.raw_os_error() == Some(16) {
            HelperError::busy(format!("{} is in use", dev.display()))
        } else {
            io(dev, &e)
        }
    })
}

fn device_size(file: &mut File, dev: &Path) -> HelperResult<u64> {
    let size = file.seek(SeekFrom::End(0)).map_err(|e| io(dev, &e))?;
    file.seek(SeekFrom::Start(0)).map_err(|e| io(dev, &e))?;
    Ok(size)
}

/// Flushes the device and drops its cached pages so the next read comes from
/// storage.
fn flush_device(file: &File, dev: &Path) -> HelperResult<()> {
    file.sync_all().map_err(|e| io(dev, &e))?;
    run("blockdev", args!["--flushbufs", dev])?;
    Ok(())
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// BLAKE3 of the first `length` bytes of `dev`, read from storage.
pub fn digest(dev: &Path, length: u64, progress: Progress<'_>) -> HelperResult<String> {
    run("blockdev", args!["--flushbufs", dev])?;
    let mut file = File::open(dev).map_err(|e| io(dev, &e))?;
    let size = device_size(&mut file, dev)?;
    if length > size {
        return Err(HelperError::invalid(format!(
            "length {length} exceeds {} ({size} bytes)",
            dev.display()
        )));
    }
    hash_stream(&mut file, dev, length, progress, |_| Ok(()))
}

fn hash_stream(
    reader: &mut impl Read,
    what: &Path,
    length: u64,
    progress: Progress<'_>,
    mut sink: impl FnMut(&[u8]) -> HelperResult<()>,
) -> HelperResult<String> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK];
    let mut done = 0u64;
    let mut next_report = 0u64;
    while done < length {
        let want = usize::try_from((length - done).min(CHUNK as u64)).expect("fits");
        let n = read_full(reader, &mut buf[..want]).map_err(|e| io(what, &e))?;
        if n == 0 {
            return Err(HelperError::backend(format!(
                "{} ended at {done} of {length} bytes",
                what.display()
            )));
        }
        hasher.update(&buf[..n]);
        sink(&buf[..n])?;
        done += n as u64;
        if done >= next_report || done == length {
            if !progress(done, length) {
                return Err(HelperError::cancelled());
            }
            next_report = done + REPORT_EVERY;
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn layout_of(dev: &Path) -> HelperResult<PartitionLayout> {
    let mut file = File::open(dev).map_err(|e| io(dev, &e))?;
    let mut head = vec![0u8; 1024];
    let n = read_full(&mut file, &mut head).map_err(|e| io(dev, &e))?;
    Ok(PartitionLayout::detect(&head[..n]))
}

/// Unmaps every block so unwritten ranges read as zeros. Returns false when
/// the device does not support discard.
fn discard(dev: &Path) -> bool {
    match run("blkdiscard", args![dev]) {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(device = %dev.display(), error = %err, "discard failed; writing every block");
            false
        }
    }
}

#[derive(Deserialize)]
struct QemuInfo {
    #[serde(rename = "virtual-size")]
    virtual_size: u64,
}

fn qemu_format(format: SourceFormat) -> &'static str {
    match format {
        SourceFormat::Raw => "raw",
        SourceFormat::Vhd => "vpc",
        SourceFormat::Vhdx => "vhdx",
    }
}

/// Virtual disk size of a source image.
pub fn inspect(path: &Path, file: &File, format: SourceFormat) -> HelperResult<u64> {
    match format {
        SourceFormat::Raw => Ok(file.metadata().map_err(|e| io(path, &e))?.len()),
        SourceFormat::Vhd | SourceFormat::Vhdx => {
            let out = run(
                "qemu-img",
                args!["info", "--output=json", "-f", qemu_format(format), path],
            )?;
            let info: QemuInfo = serde_json::from_str(&out)
                .map_err(|e| HelperError::backend(format!("qemu-img info: {e}")))?;
            Ok(info.virtual_size)
        }
    }
}

/// Writes `source` onto `dev`, flushes, and verifies by reading back.
pub fn import(
    source_path: &Path,
    mut source: File,
    format: SourceFormat,
    dev: &Path,
    progress: Progress<'_>,
) -> HelperResult<ImportResult> {
    let virtual_size = inspect(source_path, &source, format)?;
    {
        let mut probe = open_device_exclusive(dev)?;
        let size = device_size(&mut probe, dev)?;
        if virtual_size > size {
            return Err(HelperError::invalid(format!(
                "source is {virtual_size} bytes; volume is {size}"
            )));
        }
    }
    let discarded = discard(dev);
    let written_digest = match format {
        SourceFormat::Raw => {
            let mut out = open_device_exclusive(dev)?;
            let mut offset = 0u64;
            let digest = hash_stream(&mut source, source_path, virtual_size, progress, |chunk| {
                // A discarded thin volume already reads zeros here.
                if !(discarded && chunk.iter().all(|&b| b == 0)) {
                    out.seek(SeekFrom::Start(offset)).map_err(|e| io(dev, &e))?;
                    out.write_all(chunk).map_err(|e| io(dev, &e))?;
                }
                offset += chunk.len() as u64;
                Ok(())
            })?;
            flush_device(&out, dev)?;
            Some(digest)
        }
        SourceFormat::Vhd | SourceFormat::Vhdx => {
            drop(source);
            run_long(
                "qemu-img",
                args![
                    "convert",
                    "-f",
                    qemu_format(format),
                    "-O",
                    "raw",
                    "-n",
                    "-t",
                    "none",
                    source_path,
                    dev
                ],
                virtual_size,
                progress,
            )?;
            let out = open_device_exclusive(dev)?;
            flush_device(&out, dev)?;
            None
        }
    };
    let verified = digest(dev, virtual_size, progress)?;
    if let Some(written) = written_digest {
        if written != verified {
            return Err(HelperError::backend(format!(
                "read-back digest {verified} differs from written {written}"
            )));
        }
    }
    Ok(ImportResult {
        virtual_size,
        blake3: verified,
        layout: layout_of(dev)?,
    })
}

/// Comparison granularity of an incremental sync: the default thin-pool chunk
/// size, so an unchanged block keeps sharing its chunk with the parent.
pub const SYNC_BLOCK: usize = 64 * 1024;

/// Streams `length` bytes of `source` onto `dev`, writing only the
/// `SYNC_BLOCK`s that differ. Returns the source digest, bytes compared and
/// bytes written.
fn sync_stream<D: Read + Write + Seek>(
    source: &mut impl Read,
    source_path: &Path,
    dev: &mut D,
    dev_path: &Path,
    length: u64,
    progress: Progress<'_>,
) -> HelperResult<(String, u64, u64)> {
    let mut offset = 0u64;
    let mut written = 0u64;
    let mut current = vec![0u8; CHUNK];
    let digest = hash_stream(source, source_path, length, progress, |chunk| {
        let old = &mut current[..chunk.len()];
        dev.seek(SeekFrom::Start(offset))
            .map_err(|e| io(dev_path, &e))?;
        let n = read_full(dev, old).map_err(|e| io(dev_path, &e))?;
        if n != chunk.len() {
            return Err(HelperError::backend(format!(
                "{} ended at {}",
                dev_path.display(),
                offset + n as u64
            )));
        }
        for (i, (new, old)) in chunk
            .chunks(SYNC_BLOCK)
            .zip(old.chunks(SYNC_BLOCK))
            .enumerate()
        {
            if new != old {
                let at = offset + (i * SYNC_BLOCK) as u64;
                dev.seek(SeekFrom::Start(at))
                    .map_err(|e| io(dev_path, &e))?;
                dev.write_all(new).map_err(|e| io(dev_path, &e))?;
                written += new.len() as u64;
            }
        }
        offset += chunk.len() as u64;
        Ok(())
    })?;
    Ok((digest, offset, written))
}

/// Makes `dev` equal to the RAW `source` (exactly the device's size), writing
/// only what differs, then flushes and verifies by reading back.
pub fn sync(
    source_path: &Path,
    mut source: File,
    dev: &Path,
    progress: Progress<'_>,
) -> HelperResult<SyncResult> {
    let length = source.metadata().map_err(|e| io(source_path, &e))?.len();
    let mut out = open_device_exclusive(dev)?;
    let size = device_size(&mut out, dev)?;
    if length != size {
        return Err(HelperError::invalid(format!(
            "an update source must be exactly the volume's size: source is {length} bytes, \
             volume is {size}"
        )));
    }
    let (written_digest, compared, written) =
        sync_stream(&mut source, source_path, &mut out, dev, length, progress)?;
    flush_device(&out, dev)?;
    drop(out);
    let verified = digest(dev, length, progress)?;
    if verified != written_digest {
        return Err(HelperError::backend(format!(
            "read-back digest {verified} differs from the source's {written_digest}"
        )));
    }
    Ok(SyncResult {
        virtual_size: length,
        blake3: verified,
        layout: layout_of(dev)?,
        compared_bytes: compared,
        written_bytes: written,
    })
}

/// Copies the first `length` bytes of `dev` into `dest` and verifies the copy.
pub fn export(
    dev: &Path,
    length: u64,
    dest_path: &Path,
    mut dest: File,
    progress: Progress<'_>,
) -> HelperResult<String> {
    run("blockdev", args!["--flushbufs", dev])?;
    let mut src = File::open(dev).map_err(|e| io(dev, &e))?;
    let size = device_size(&mut src, dev)?;
    if length > size {
        return Err(HelperError::invalid(format!(
            "length {length} exceeds the volume ({size})"
        )));
    }
    // Zero chunks become holes, so a mostly empty thin volume exports to a
    // mostly sparse file. The digest is of the source; the re-read below
    // checks the file, holes included.
    let result = hash_stream(&mut src, dev, length, progress, |chunk| {
        write_sparse(&mut dest, chunk).map_err(|e| io(dest_path, &e))
    })
    .and_then(|digest| {
        // A trailing hole needs the length set explicitly.
        dest.set_len(length).map_err(|e| io(dest_path, &e))?;
        dest.sync_all().map_err(|e| io(dest_path, &e))?;
        let mut check = File::open(dest_path).map_err(|e| io(dest_path, &e))?;
        let reread = hash_stream(&mut check, dest_path, length, &|_, _| true, |_| Ok(()))?;
        if reread != digest {
            return Err(HelperError::backend(format!(
                "{} reads back as {reread}, wrote {digest}",
                dest_path.display()
            )));
        }
        Ok(digest)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(dest_path);
    }
    result
}

/// Writes `chunk` at the current position, or skips over it (leaving a
/// hole) when it is all zeros. The caller sets the final length.
fn write_sparse(dest: &mut File, chunk: &[u8]) -> std::io::Result<()> {
    if chunk.iter().all(|&b| b == 0) {
        let len = i64::try_from(chunk.len()).map_err(std::io::Error::other)?;
        dest.seek(SeekFrom::Current(len)).map(|_| ())
    } else {
        dest.write_all(chunk)
    }
}

/// GPT for a UEFI Windows system disk: ESP, MSR, then the Windows partition.
const WINDOWS_GPT: &str = "label: gpt\n\
size=260MiB, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"EFI system partition\"\n\
size=16MiB, type=E3C9E316-0B5C-4DB8-817D-F92DF00215AE, name=\"Microsoft reserved partition\"\n\
type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"Basic data partition\"\n";

struct Loop(String);

impl Drop for Loop {
    fn drop(&mut self) {
        if let Err(err) = run("losetup", args!["--detach", self.0]) {
            tracing::error!(device = %self.0, error = %err, "cannot detach loop device");
        }
    }
}

fn wait_for(path: &Path) -> HelperResult<()> {
    for _ in 0..100 {
        if path.exists() {
            return Ok(());
        }
        let _ = run("udevadm", args!["settle", "--timeout=1"]);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(HelperError::backend(format!(
        "{} did not appear",
        path.display()
    )))
}

/// Partitions `dev`, applies image `index` of `wim`, and installs its UEFI boot
/// manager files on the ESP. The BCD store is not written: Windows' own
/// `bcdboot` creates it (see docs/lab/storage.md, "WIM deployment").
pub fn wim_deploy(
    wim_path: &Path,
    wim: File,
    index: u32,
    dev: &Path,
    progress: Progress<'_>,
) -> HelperResult<ImportResult> {
    if index == 0 {
        return Err(HelperError::invalid("WIM image indexes start at 1"));
    }
    drop(wim);
    let size = {
        let mut probe = open_device_exclusive(dev)?;
        device_size(&mut probe, dev)?
    };
    if size < 1 << 30 {
        return Err(HelperError::invalid(
            "a Windows volume needs at least 1 GiB",
        ));
    }
    discard(dev);
    let loop_dev = run("losetup", args!["--find", "--show", "--partscan", dev])?;
    let lo = Loop(loop_dev.trim().to_owned());
    run_input(
        "sfdisk",
        args!["--quiet", "--wipe", "always", lo.0],
        Some(WINDOWS_GPT),
    )?;
    let _ = run("partx", args!["--update", lo.0]);
    let esp = PathBuf::from(format!("{}p1", lo.0));
    let windows = PathBuf::from(format!("{}p3", lo.0));
    wait_for(&esp)?;
    wait_for(&windows)?;

    run("mkfs.fat", args!["-F", "32", "-n", "SYSTEM", esp])?;
    run(
        "mkntfs",
        args!["--quick", "--force", "--label", "Windows", windows],
    )?;
    run_long(
        "wimapply",
        args![wim_path, index.to_string(), windows],
        size,
        progress,
    )?;

    let scratch = std::env::temp_dir().join(format!("diskora-wim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).map_err(|e| io(&scratch, &e))?;
    let boot = (|| {
        run(
            "wimextract",
            args![
                wim_path,
                index.to_string(),
                "/Windows/Boot/EFI",
                "--dest-dir",
                scratch,
                "--no-acls"
            ],
        )
        .map_err(|e| {
            HelperError::invalid(format!("the image has no /Windows/Boot/EFI: {}", e.message))
        })?;
        let efi = scratch.join("EFI");
        if !efi.join("bootmgfw.efi").is_file() {
            return Err(HelperError::invalid(
                "the image has no Windows/Boot/EFI/bootmgfw.efi",
            ));
        }
        let img = esp.to_string_lossy().into_owned();
        run(
            "mmd",
            args![
                "-i",
                img,
                "::/EFI",
                "::/EFI/Microsoft",
                "::/EFI/Microsoft/Boot",
                "::/EFI/Boot"
            ],
        )?;
        let entries = std::fs::read_dir(&efi).map_err(|e| io(&efi, &e))?;
        for entry in entries.flatten() {
            run(
                "mcopy",
                args!["-s", "-i", img, entry.path(), "::/EFI/Microsoft/Boot/"],
            )?;
        }
        run(
            "mcopy",
            args![
                "-i",
                img,
                efi.join("bootmgfw.efi"),
                "::/EFI/Boot/bootx64.efi"
            ],
        )?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    boot?;
    drop(lo);

    let out = open_device_exclusive(dev)?;
    flush_device(&out, dev)?;
    drop(out);
    Ok(ImportResult {
        virtual_size: size,
        blake3: digest(dev, size, progress)?,
        layout: layout_of(dev)?,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn sparse_export_reads_back_identical() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.raw");
        let mut dest = File::create(&path).unwrap();
        let data: Vec<u8> = (0..CHUNK).map(|i| (i % 251) as u8 | 1).collect();
        let zeros = vec![0u8; CHUNK];
        let mut expected = Vec::new();
        // Data, a hole, data with a zero tail, then a trailing hole.
        for chunk in [&data[..], &zeros[..], &data[..CHUNK / 2], &zeros[..]] {
            write_sparse(&mut dest, chunk).unwrap();
            expected.extend_from_slice(chunk);
        }
        dest.set_len(expected.len() as u64).unwrap();
        drop(dest);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
    }

    #[test]
    fn sync_writes_only_the_blocks_that_differ() {
        let len = 3 * CHUNK + SYNC_BLOCK / 2;
        let old: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut new = old.clone();
        // One byte in the second block, and the whole ragged last block.
        new[SYNC_BLOCK + 7] ^= 0xff;
        new[len - 1] ^= 0xff;
        let mut dev = Cursor::new(old.clone());
        let (digest, compared, written) = sync_stream(
            &mut Cursor::new(new.clone()),
            Path::new("new.img"),
            &mut dev,
            Path::new("dev"),
            len as u64,
            &|_, _| true,
        )
        .unwrap();
        assert_eq!(dev.into_inner(), new);
        assert_eq!(digest, blake3::hash(&new).to_hex().to_string());
        assert_eq!(compared, len as u64);
        assert_eq!(written, (SYNC_BLOCK + SYNC_BLOCK / 2) as u64);

        let mut same = Cursor::new(new.clone());
        let (_, _, written) = sync_stream(
            &mut Cursor::new(new.clone()),
            Path::new("new.img"),
            &mut same,
            Path::new("dev"),
            len as u64,
            &|_, _| true,
        )
        .unwrap();
        assert_eq!(written, 0, "an identical source writes nothing");
    }
}
