//! `--pipe <path>`: serve one client over a private local socket instead of
//! stdio, the way the stock server does.
//!
//! * Unix: `<path>` must not exist. It becomes a directory only the current
//!   user can enter, holding the socket `<path>/socket`.
//! * Windows: `<path>` names a named pipe (`\\.\pipe\...`) that only the
//!   current user may open. The synchronous client uses this on Windows.

use std::io::{Read, Write};

pub type Streams = (Box<dyn Read + Send>, Box<dyn Write + Send>);

#[cfg(unix)]
pub fn accept(path: &str) -> std::io::Result<Streams> {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::path::Path;

    let dir = Path::new(path);
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let socket = dir.join("socket");
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let (stream, _) = listener.accept()?;
    drop(listener);
    let reader = stream.try_clone()?;
    Ok((Box::new(reader), Box::new(stream)))
}

#[cfg(unix)]
pub fn cleanup(path: Option<&str>) {
    if let Some(path) = path {
        let dir = std::path::Path::new(path);
        let _ = std::fs::remove_file(dir.join("socket"));
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(windows)]
pub fn accept(path: &str) -> std::io::Result<Streams> {
    windows::accept(path)
}

#[cfg(windows)]
pub fn cleanup(_path: Option<&str>) {}

#[cfg(not(any(unix, windows)))]
pub fn accept(_path: &str) -> std::io::Result<Streams> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "--pipe is not supported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
pub fn cleanup(_path: Option<&str>) {}

/// Named pipes through the Win32 API. Untested: tsover's tests run on macOS
/// and Linux only.
#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io::{self, Read, Write};
    use std::ptr::{null, null_mut};
    use std::sync::Arc;

    type Handle = *mut c_void;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_PIPE_CONNECTED: i32 = 535;
    const ERROR_IO_PENDING: i32 = 997;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const SDDL_REVISION_1: u32 = 1;
    const BUFFER_SIZE: u32 = 64 * 1024;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buffer: u32,
            in_buffer: u32,
            timeout: u32,
            attributes: *mut SecurityAttributes,
        ) -> Handle;
        fn ConnectNamedPipe(pipe: Handle, overlapped: *mut Overlapped) -> i32;
        fn ReadFile(
            file: Handle,
            buffer: *mut u8,
            length: u32,
            read: *mut u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            file: Handle,
            buffer: *const u8,
            length: u32,
            written: *mut u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn GetOverlappedResult(
            file: Handle,
            overlapped: *mut Overlapped,
            transferred: *mut u32,
            wait: i32,
        ) -> i32;
        fn CreateEventW(
            attributes: *mut c_void,
            manual_reset: i32,
            initial: i32,
            name: *const u16,
        ) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            class: u32,
            info: *mut c_void,
            length: u32,
            returned: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn invalid(handle: Handle) -> bool {
        handle.is_null() || handle as isize == -1
    }

    /// `D:P(A;;GA;;;<user SID>)`: full access for the current user only.
    fn security_descriptor() -> io::Result<*mut c_void> {
        unsafe {
            let mut token: Handle = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut length = 0u32;
            GetTokenInformation(token, TOKEN_USER_CLASS, null_mut(), 0, &mut length);
            // u64 elements keep the SID pointer at the start aligned.
            let mut buffer = vec![0u64; (length as usize).div_ceil(8).max(1)];
            let ok = GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            );
            // Read the failure before CloseHandle can overwrite it.
            let failure = (ok == 0).then(io::Error::last_os_error);
            CloseHandle(token);
            if let Some(error) = failure {
                return Err(error);
            }
            // TOKEN_USER starts with SID_AND_ATTRIBUTES, which starts with the SID pointer.
            let sid = *(buffer.as_ptr() as *const *mut c_void);
            let mut sid_text: *mut u16 = null_mut();
            if ConvertSidToStringSidW(sid, &mut sid_text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut sid_length = 0;
            while *sid_text.add(sid_length) != 0 {
                sid_length += 1;
            }
            let sid_string =
                String::from_utf16_lossy(std::slice::from_raw_parts(sid_text, sid_length));
            LocalFree(sid_text.cast());
            let sddl = wide(&format!("D:P(A;;GA;;;{sid_string})"));
            let mut descriptor: *mut c_void = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(descriptor)
        }
    }

    struct Pipe {
        handle: Handle,
    }

    // The handle is only used through overlapped operations, each with its
    // own OVERLAPPED structure and event, which Windows allows concurrently.
    unsafe impl Send for Pipe {}
    unsafe impl Sync for Pipe {}

    impl Drop for Pipe {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    impl Pipe {
        /// Runs one overlapped operation to completion. `start` returns the
        /// result of the Win32 call.
        fn complete(&self, start: impl FnOnce(*mut Overlapped) -> i32) -> io::Result<u32> {
            unsafe {
                let event = CreateEventW(null_mut(), 1, 0, null());
                if invalid(event) {
                    return Err(io::Error::last_os_error());
                }
                let mut overlapped = Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    event,
                };
                let mut result = Ok(0);
                if start(&mut overlapped) == 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(ERROR_IO_PENDING) {
                        result = Err(error);
                    }
                }
                if result.is_ok() {
                    let mut transferred = 0u32;
                    result =
                        if GetOverlappedResult(self.handle, &mut overlapped, &mut transferred, 1)
                            == 0
                        {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(transferred)
                        };
                }
                CloseHandle(event);
                result
            }
        }
    }

    struct End(Arc<Pipe>);

    impl Read for End {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let length = buffer.len().min(u32::MAX as usize) as u32;
            let handle = self.0.handle;
            match self.0.complete(|overlapped| unsafe {
                ReadFile(handle, buffer.as_mut_ptr(), length, null_mut(), overlapped)
            }) {
                Ok(read) => Ok(read as usize),
                Err(error) if error.raw_os_error() == Some(ERROR_BROKEN_PIPE) => Ok(0),
                Err(error) => Err(error),
            }
        }
    }

    impl Write for End {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            let length = buffer.len().min(u32::MAX as usize) as u32;
            let handle = self.0.handle;
            self.0
                .complete(|overlapped| unsafe {
                    WriteFile(handle, buffer.as_ptr(), length, null_mut(), overlapped)
                })
                .map(|written| written as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn accept(path: &str) -> io::Result<super::Streams> {
        let descriptor = security_descriptor()?;
        let mut attributes = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor,
            inherit: 0,
        };
        let name = wide(path);
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                BUFFER_SIZE,
                BUFFER_SIZE,
                0,
                &mut attributes,
            )
        };
        // Read the failure before LocalFree can overwrite it.
        let failure = invalid(handle).then(io::Error::last_os_error);
        unsafe {
            LocalFree(descriptor);
        }
        if let Some(error) = failure {
            return Err(error);
        }
        let pipe = Arc::new(Pipe { handle });
        match pipe.complete(|overlapped| unsafe { ConnectNamedPipe(handle, overlapped) }) {
            Ok(_) => {}
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED) => {}
            Err(error) => return Err(error),
        }
        Ok((Box::new(End(pipe.clone())), Box::new(End(pipe))))
    }
}
