//! SFTP subsystem backed by the real filesystem.
//!
//! `scp` and `sftp` both go through here (modern OpenSSH uses the SFTP
//! subsystem for `scp`). The handler serves whatever the process can already
//! reach: it never changes user identity, so the file permissions of the
//! EasyTier process are the permissions of every SFTP session.
//!
//! Handles are kept in a per-session table instead of being composed from
//! paths, because SFTP clients may rename or delete a file while it is open.

use std::{
    collections::HashMap,
    io::{ErrorKind, SeekFrom},
    path::{Component, Path, PathBuf},
};

use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Status, StatusCode, Version,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::Mutex,
};

/// One open file or directory, keyed by the handle string given to the client.
enum OpenHandle {
    File {
        file: fs::File,
        writable: bool,
    },
    Directory {
        path: PathBuf,
        /// Directory entries are listed once per `readdir` handle, per spec.
        entries: Option<Vec<File>>,
    },
}

/// SFTP session state.
pub struct SftpSession {
    handles: Mutex<HashMap<String, OpenHandle>>,
    next_handle: Mutex<u64>,
    /// When set, every path is resolved inside this directory.
    root: Option<PathBuf>,
    initialized: bool,
}

impl SftpSession {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            handles: Mutex::new(HashMap::new()),
            next_handle: Mutex::new(0),
            root,
            initialized: false,
        }
    }

    /// Resolves a client path to a real path, refusing escapes from `root`.
    fn resolve(&self, path: &str) -> Result<PathBuf, StatusCode> {
        let Some(root) = &self.root else {
            return Ok(PathBuf::from(path));
        };
        // A client path is absolute in the SFTP namespace; join it under the
        // configured root without letting `..` climb back out.
        let mut resolved = root.clone();
        for component in Path::new(path).components() {
            match component {
                Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
                Component::ParentDir => {
                    if !resolved.pop() || !resolved.starts_with(root) {
                        return Err(StatusCode::PermissionDenied);
                    }
                }
                Component::Normal(part) => resolved.push(part),
            }
        }
        if !resolved.starts_with(root) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(resolved)
    }

    async fn allocate_handle(&self) -> String {
        let mut next = self.next_handle.lock().await;
        *next += 1;
        format!("h{}", *next)
    }

    fn status(id: u32, code: StatusCode) -> Status {
        Status {
            id,
            status_code: code,
            error_message: code.to_string(),
            language_tag: "en-US".to_owned(),
        }
    }

    fn ok(id: u32) -> Status {
        Self::status(id, StatusCode::Ok)
    }
}

/// Maps an I/O error onto the SFTP status a client understands.
fn io_status(id: u32, error: &std::io::Error) -> Status {
    let code = match error.kind() {
        ErrorKind::NotFound => StatusCode::NoSuchFile,
        ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    };
    status_with_message(id, code, error.to_string())
}

fn status_with_message(id: u32, code: StatusCode, message: String) -> Status {
    Status {
        id,
        status_code: code,
        error_message: message,
        language_tag: "en-US".to_owned(),
    }
}

impl russh_sftp::server::Handler for SftpSession {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        self.initialized = true;
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        // `sftp` sends "." first to learn the start directory; answering with
        // an absolute path is what makes `scp` and relative paths work.
        let resolved = self.resolve(&path)?;
        let resolved = if resolved.is_absolute() {
            resolved
        } else {
            std::env::current_dir()
                .map_err(|_| StatusCode::Failure)?
                .join(resolved)
        };
        Ok(Name {
            id,
            files: vec![File::dummy(resolved.to_string_lossy().to_string())],
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.resolve(&filename)?;
        let mut options = fs::OpenOptions::new();
        options.read(pflags.contains(OpenFlags::READ));
        if pflags.contains(OpenFlags::WRITE) {
            options.write(true);
        }
        if pflags.contains(OpenFlags::APPEND) {
            options.append(true);
        }
        if pflags.contains(OpenFlags::CREATE) {
            if pflags.contains(OpenFlags::EXCLUDE) {
                options.create_new(true);
            } else {
                options.create(true);
            }
        }
        if pflags.contains(OpenFlags::TRUNCATE) {
            options.truncate(true);
        }

        let file = options
            .open(&path)
            .await
            .map_err(|error| log_and(&path, &error))?;
        let handle = self.allocate_handle().await;
        self.handles.lock().await.insert(
            handle.clone(),
            OpenHandle::File {
                file,
                writable: pflags.contains(OpenFlags::WRITE) || pflags.contains(OpenFlags::APPEND),
            },
        );
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        self.handles.lock().await.remove(&handle);
        Ok(Self::ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let mut handles = self.handles.lock().await;
        let Some(OpenHandle::File { file, .. }) = handles.get_mut(&handle) else {
            return Err(StatusCode::Failure);
        };
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|_| StatusCode::Failure)?;
        let mut buffer = vec![0u8; len as usize];
        let mut filled = 0usize;
        // A short read is common on regular files; keep going until the client's
        // request is satisfied or the file ends, because returning short reads
        // makes many clients treat the file as truncated.
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..]).await {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(log_and_code(&error)),
            }
        }
        buffer.truncate(filled);
        if buffer.is_empty() {
            // EOF is signalled as an error per the SFTP draft.
            return Err(StatusCode::Eof);
        }
        Ok(Data { id, data: buffer })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let mut handles = self.handles.lock().await;
        let Some(OpenHandle::File { file, writable }) = handles.get_mut(&handle) else {
            return Err(StatusCode::Failure);
        };
        if !*writable {
            return Ok(Self::status(id, StatusCode::PermissionDenied));
        }
        if let Err(error) = file.seek(SeekFrom::Start(offset)).await {
            return Ok(status_with_message(
                id,
                StatusCode::Failure,
                error.to_string(),
            ));
        }
        match file.write_all(&data).await {
            Ok(()) => {
                // Clients rely on the data surviving the close that follows.
                let _ = file.flush().await;
                Ok(Self::ok(id))
            }
            Err(error) => Ok(status_with_message(
                id,
                StatusCode::Failure,
                error.to_string(),
            )),
        }
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let path = self.resolve(&path)?;
        let metadata = fs::symlink_metadata(&path)
            .await
            .map_err(|error| log_and(&path, &error))?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&metadata),
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let path = self.resolve(&path)?;
        let metadata = fs::metadata(&path)
            .await
            .map_err(|error| log_and(&path, &error))?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&metadata),
        })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        let handles = self.handles.lock().await;
        let attrs = match handles.get(&handle) {
            Some(OpenHandle::File { file, .. }) => file
                .metadata()
                .await
                .map(|metadata| FileAttributes::from(&metadata))
                .map_err(|_| StatusCode::Failure)?,
            Some(OpenHandle::Directory { path, .. }) => fs::metadata(path)
                .await
                .map(|metadata| FileAttributes::from(&metadata))
                .map_err(|_| StatusCode::Failure)?,
            None => return Err(StatusCode::Failure),
        };
        Ok(Attrs { id, attrs })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = self.resolve(&path)?;
        apply_attrs(&path, &attrs).await?;
        Ok(Self::ok(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = {
            let handles = self.handles.lock().await;
            match handles.get(&handle) {
                Some(OpenHandle::Directory { path, .. }) => Some(path.clone()),
                // A file handle has no stable path; only size and times can be
                // applied, and only through the open descriptor.
                Some(OpenHandle::File { .. }) => None,
                None => return Err(StatusCode::Failure),
            }
        };
        if let Some(path) = path {
            apply_attrs(&path, &attrs).await?;
        } else {
            let handles = self.handles.lock().await;
            if let Some(OpenHandle::File { file, .. }) = handles.get(&handle)
                && let Some(size) = attrs.size
            {
                file.set_len(size).await.map_err(|_| StatusCode::Failure)?;
            }
        }
        Ok(Self::ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let path = self.resolve(&path)?;
        // Fail early for a missing directory, matching client expectations.
        if !fs::metadata(&path)
            .await
            .map_err(|error| log_and(&path, &error))?
            .is_dir()
        {
            return Err(StatusCode::Failure);
        }
        let handle = self.allocate_handle().await;
        self.handles.lock().await.insert(
            handle.clone(),
            OpenHandle::Directory {
                path,
                entries: None,
            },
        );
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        let mut handles = self.handles.lock().await;
        let Some(OpenHandle::Directory { path, entries }) = handles.get_mut(&handle) else {
            return Err(StatusCode::Failure);
        };
        if entries.is_none() {
            let mut dir = fs::read_dir(&*path)
                .await
                .map_err(|error| log_and(path, &error))?;
            let mut listed = Vec::new();
            while let Some(entry) = dir.next_entry().await.map_err(|_| StatusCode::Failure)? {
                // A vanished entry must not abort the whole listing.
                let Ok(metadata) = entry.metadata().await else {
                    continue;
                };
                listed.push(File::new(
                    entry.file_name().to_string_lossy().to_string(),
                    FileAttributes::from(&metadata),
                ));
            }
            *entries = Some(listed);
        }
        match entries {
            Some(listed) if !listed.is_empty() => Ok(Name {
                id,
                files: std::mem::take(listed),
            }),
            _ => Err(StatusCode::Eof),
        }
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        let path = self.resolve(&filename)?;
        match fs::remove_file(&path).await {
            Ok(()) => Ok(Self::ok(id)),
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "sftp remove failed");
                Ok(io_status(id, &error))
            }
        }
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = self.resolve(&path)?;
        match fs::create_dir(&path).await {
            Ok(()) => Ok(Self::ok(id)),
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "sftp mkdir failed");
                Ok(io_status(id, &error))
            }
        }
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        let path = self.resolve(&path)?;
        match fs::remove_dir(&path).await {
            Ok(()) => Ok(Self::ok(id)),
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "sftp rmdir failed");
                Ok(io_status(id, &error))
            }
        }
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, Self::Error> {
        let old = self.resolve(&oldpath)?;
        let new = self.resolve(&newpath)?;
        match fs::rename(&old, &new).await {
            Ok(()) => Ok(Self::ok(id)),
            Err(error) => {
                tracing::debug!(%error, "sftp rename failed");
                Ok(io_status(id, &error))
            }
        }
    }

    async fn readlink(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let path = self.resolve(&path)?;
        let target = fs::read_link(&path)
            .await
            .map_err(|error| log_and(&path, &error))?;
        Ok(Name {
            id,
            files: vec![File::dummy(target.to_string_lossy().to_string())],
        })
    }

    async fn symlink(
        &mut self,
        id: u32,
        linkpath: String,
        targetpath: String,
    ) -> Result<Status, Self::Error> {
        // SFTP sends (linkpath, targetpath) in the opposite order from POSIX
        // `symlink(target, link)`, which is a well-known interop trap.
        let link = self.resolve(&linkpath)?;
        let target = self.resolve(&targetpath)?;
        match symlink_file(&target, &link).await {
            Ok(()) => Ok(Self::ok(id)),
            Err(error) => {
                tracing::debug!(%error, "sftp symlink failed");
                Ok(io_status(id, &error))
            }
        }
    }
}

#[cfg(unix)]
async fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
    tokio::fs::symlink(target, link).await
}

#[cfg(windows)]
async fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
    tokio::fs::symlink_file(target, link).await
}

async fn apply_attrs(path: &Path, attrs: &FileAttributes) -> Result<(), StatusCode> {
    if let Some(permissions) = attrs.permissions {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(path, std::fs::Permissions::from_mode(permissions))
                .await
                .map_err(|_| StatusCode::PermissionDenied)?;
        }
        #[cfg(not(unix))]
        {
            let readonly = permissions & 0o200 == 0;
            let mut current = fs::metadata(path)
                .await
                .map_err(|_| StatusCode::Failure)?
                .permissions();
            current.set_readonly(readonly);
            fs::set_permissions(path, current)
                .await
                .map_err(|_| StatusCode::Failure)?;
        }
    }
    if let Some(size) = attrs.size {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .await
            .map_err(|_| StatusCode::Failure)?
            .set_len(size)
            .await
            .map_err(|_| StatusCode::Failure)?;
    }
    Ok(())
}

fn log_and(path: &Path, error: &std::io::Error) -> StatusCode {
    tracing::debug!(path = %path.display(), %error, "sftp request failed");
    match error.kind() {
        ErrorKind::NotFound => StatusCode::NoSuchFile,
        ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}

fn log_and_code(error: &std::io::Error) -> StatusCode {
    tracing::debug!(%error, "sftp request failed");
    StatusCode::Failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh_sftp::server::Handler as _;

    #[tokio::test]
    async fn handles_files_directories_and_path_escape() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SftpSession::new(Some(dir.path().to_path_buf()));

        session
            .mkdir(1, "/sub".to_owned(), FileAttributes::default())
            .await
            .expect("mkdir");
        assert!(dir.path().join("sub").is_dir());

        let handle = session
            .open(
                2,
                "/sub/file.txt".to_owned(),
                OpenFlags::WRITE | OpenFlags::CREATE,
                FileAttributes::default(),
            )
            .await
            .expect("open for write")
            .handle;
        session
            .write(3, handle.clone(), 0, b"hello".to_vec())
            .await
            .expect("write");
        session.close(4, handle.clone()).await.expect("close");

        let handle = session
            .open(
                5,
                "/sub/file.txt".to_owned(),
                OpenFlags::READ,
                FileAttributes::default(),
            )
            .await
            .expect("open for read")
            .handle;
        let data = session.read(6, handle.clone(), 0, 16).await.expect("read");
        assert_eq!(data.data, b"hello");
        assert_eq!(
            session.read(7, handle.clone(), 5, 16).await.unwrap_err(),
            StatusCode::Eof
        );
        session.close(8, handle).await.unwrap();

        let dir_handle = session
            .opendir(9, "/sub".to_owned())
            .await
            .expect("opendir")
            .handle;
        let listing = session.readdir(9, dir_handle).await.expect("readdir");
        assert_eq!(listing.files.len(), 1);
        assert_eq!(listing.files[0].filename, "file.txt");

        // A client must not be able to climb out of the configured root.
        assert_eq!(
            session.resolve("../../etc/passwd"),
            Err(StatusCode::PermissionDenied)
        );
    }

    #[tokio::test]
    async fn realpath_returns_an_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SftpSession::new(Some(dir.path().to_path_buf()));
        let name = session.realpath(1, ".".to_owned()).await.expect("realpath");
        assert!(Path::new(&name.files[0].filename).is_absolute());
    }
}
