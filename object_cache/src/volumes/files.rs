/*
Copyright 2026 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

//! Regular-file operations anchored to open volume and parent directories.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use rpc::flame::v1::VolumeFileHeader;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use sha2::{Digest, Sha256};
use tonic::Status;

pub(super) const CHUNK_SIZE: usize = 1 << 20;
const UPLOAD_FILE: &str = "data";

fn io_error(error: std::io::Error) -> Status {
    match error.kind() {
        std::io::ErrorKind::NotFound => Status::not_found("volume file or parent not found"),
        std::io::ErrorKind::AlreadyExists => Status::already_exists("volume file already exists"),
        std::io::ErrorKind::PermissionDenied => {
            Status::permission_denied("volume file access denied")
        }
        _ => Status::internal(format!("volume file I/O: {error}")),
    }
}

fn fs_error(error: rustix::io::Errno) -> Status {
    if matches!(error, rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) {
        Status::invalid_argument("volume paths cannot traverse symlinks or non-directories")
    } else {
        io_error(error.into())
    }
}

pub(super) fn validate_path(path: &str) -> Result<(), Status> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\0')
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(Status::invalid_argument(
            "expected a normalized volume-relative file path",
        ));
    }
    Ok(())
}

pub(super) fn validate_header(header: &VolumeFileHeader) -> Result<(), Status> {
    common::apis::normalize_volume_name(&header.volume_name).map_err(Status::from)?;
    validate_path(&header.path)?;
    if header.sha256.len() != 32 {
        return Err(Status::invalid_argument(
            "SHA-256 must contain exactly 32 bytes",
        ));
    }
    Ok(())
}

fn parent(root: &Path, path: &str) -> Result<(File, String), Status> {
    validate_path(path)?;
    let mut directory = File::from(
        fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(fs_error)?,
    );
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Ok((directory, part.to_owned()));
        }
        directory = File::from(
            fs::openat(
                &directory,
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(fs_error)?,
        );
    }
    unreachable!("validate_path rejects an empty path")
}

fn destination(directory: &File, name: &str) -> Result<(), Status> {
    match fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile => Err(
            Status::invalid_argument("volume transfers require regular files"),
        ),
        Ok(_) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(fs_error(error)),
    }
}

/// A temporary upload is removed unless a verified request publishes it.
pub(super) struct Upload {
    directory: File,
    staging: File,
    file: Option<File>,
    temporary: String,
    name: String,
    header: VolumeFileHeader,
    size: u64,
    hash: Sha256,
}

impl Upload {
    pub(super) fn new(root: &Path, header: VolumeFileHeader) -> Result<Self, Status> {
        validate_header(&header)?;
        let (directory, name) = parent(root, &header.path)?;
        destination(&directory, &name)?;
        let temporary = format!(".flame-upload-{}", uuid::Uuid::new_v4());
        // Keep the unpublished file out of the shared directory namespace.
        // A held staging FD also prevents a renamed path redirecting publication.
        fs::mkdirat(&directory, temporary.as_str(), Mode::RWXU).map_err(fs_error)?;
        let staging = match fs::openat(
            &directory,
            temporary.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(error) => {
                let _ = fs::unlinkat(&directory, temporary.as_str(), AtFlags::REMOVEDIR);
                return Err(fs_error(error));
            }
        };
        let file = match fs::openat(
            &staging,
            UPLOAD_FILE,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => File::from(fd),
            Err(error) => {
                let _ = fs::unlinkat(&directory, temporary.as_str(), AtFlags::REMOVEDIR);
                return Err(fs_error(error));
            }
        };
        Ok(Self {
            directory,
            staging,
            file: Some(file),
            temporary,
            name,
            header,
            size: 0,
            hash: Sha256::new(),
        })
    }

    pub(super) fn write(&mut self, data: &[u8]) -> Result<(), Status> {
        if data.len() > CHUNK_SIZE {
            return Err(Status::invalid_argument("file chunks cannot exceed 1 MiB"));
        }
        self.size = self
            .size
            .checked_add(data.len() as u64)
            .ok_or_else(|| Status::invalid_argument("file length overflow"))?;
        if self.size > self.header.size {
            return Err(Status::data_loss("upload exceeds declared file length"));
        }
        self.file
            .as_mut()
            .expect("upload file remains open until publication")
            .write_all(data)
            .map_err(io_error)?;
        self.hash.update(data);
        Ok(())
    }

    pub(super) fn is_completed(&self) -> bool {
        self.size == self.header.size
    }

    pub(super) fn finish(mut self, overwrite: bool) -> Result<(), Status> {
        if self.size != self.header.size
            || std::mem::take(&mut self.hash).finalize().as_slice() != self.header.sha256
        {
            return Err(Status::data_loss("upload length or SHA-256 mismatch"));
        }
        {
            let file = self
                .file
                .take()
                .expect("upload file is open before publication");
            file.sync_all().map_err(io_error)?;
        }
        destination(&self.directory, &self.name)?;
        if overwrite {
            fs::renameat(
                &self.staging,
                UPLOAD_FILE,
                &self.directory,
                self.name.as_str(),
            )
            .map_err(fs_error)?;
        } else {
            // linkat creates the destination atomically only when it is absent.
            fs::linkat(
                &self.staging,
                UPLOAD_FILE,
                &self.directory,
                self.name.as_str(),
                AtFlags::empty(),
            )
            .map_err(fs_error)?;
            fs::unlinkat(&self.staging, UPLOAD_FILE, AtFlags::empty()).map_err(fs_error)?;
        }
        self.directory.sync_all().map_err(io_error)
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        // NFS keeps an open unlinked file as .nfs*, preventing staging removal.
        {
            let _file = self.file.take();
        }
        let _ = fs::unlinkat(&self.staging, UPLOAD_FILE, AtFlags::empty());
        let _ = fs::unlinkat(&self.directory, self.temporary.as_str(), AtFlags::REMOVEDIR);
    }
}

pub(super) fn open_download(root: &Path, path: &str) -> Result<File, Status> {
    let (directory, name) = parent(root, path)?;
    let file = File::from(
        fs::openat(
            &directory,
            name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(fs_error)?,
    );
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(Status::invalid_argument(
            "volume transfers require regular files",
        ));
    }
    Ok(file)
}

pub(super) fn download_header(
    file: &mut File,
    volume_name: String,
    path: String,
    cancelled: impl Fn() -> bool,
) -> Result<VolumeFileHeader, Status> {
    let mut hash = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = vec![0_u8; CHUNK_SIZE];
    loop {
        if cancelled() {
            return Err(Status::cancelled("download cancelled"));
        }
        let length = file.read(&mut buffer).map_err(io_error)?;
        if length == 0 {
            break;
        }
        size = size
            .checked_add(length as u64)
            .ok_or_else(|| Status::data_loss("file length overflow"))?;
        hash.update(&buffer[..length]);
    }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    Ok(VolumeFileHeader {
        volume_name,
        path,
        size,
        sha256: hash.finalize().to_vec(),
    })
}

pub(super) fn read(file: &mut File, buffer: &mut [u8]) -> Result<usize, Status> {
    file.read(buffer).map_err(io_error)
}

#[cfg(test)]
#[path = "tests/files.rs"]
mod tests;
