//! Keep native capture descriptors out of exec'd Luna clients.
//!
//! Run only in the forked child: changing flags in the multithreaded parent
//! races native opens. Mark CLOEXEC rather than closing immediately so Rust's
//! exec-error pipe remains usable if exec fails. Stdio (0..=2) stays intact.

use std::io;

pub(super) fn close_on_exec() -> io::Result<()> {
    // Use the syscall directly to retain the webOS glibc 2.28 ABI floor.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } == 0
    {
        return Ok(());
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ENOSYS | libc::EINVAL) => proc_close_on_exec(),
        _ => Err(io::Error::last_os_error()),
    }
}

// Older webOS kernels lack close_range(CLOEXEC). Enumerate in the child, using
// fixed storage and syscalls rather than allocating opendir/readdir wrappers.
// This also handles descriptors above a subsequently lowered RLIMIT_NOFILE.
fn proc_close_on_exec() -> io::Result<()> {
    let directory = unsafe {
        libc::open(
            c"/proc/self/fd".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if directory < 0 {
        return Err(io::Error::last_os_error());
    }
    let result = mark_directory_entries(directory);
    unsafe { libc::close(directory) };
    result
}

fn mark_directory_entries(directory: libc::c_int) -> io::Result<()> {
    let mut buffer = [0u8; 4096];
    loop {
        let length = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                directory,
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
        if length < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        if length == 0 {
            return Ok(());
        }
        let mut offset = 0;
        let length = length as usize;
        while offset < length {
            // linux_dirent64: u64 inode, i64 offset, u16 reclen, u8 type,
            // then a NUL-terminated decimal descriptor name (also ".", "..").
            if length - offset < 20 {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let record_length =
                u16::from_ne_bytes([buffer[offset + 16], buffer[offset + 17]]) as usize;
            if record_length < 20 || record_length > length - offset {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let name = &buffer[offset + 19..offset + record_length];
            if let Some(fd) = descriptor_number(name).filter(|fd| *fd >= 3) {
                if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            offset += record_length;
        }
    }
}

fn descriptor_number(name: &[u8]) -> Option<libc::c_int> {
    let mut fd: libc::c_int = 0;
    for (digits, &byte) in name.iter().enumerate() {
        if byte == 0 {
            return (digits > 0).then_some(fd);
        }
        if !byte.is_ascii_digit() {
            return None;
        }
        fd = fd.checked_mul(10)?.checked_add(i32::from(byte - b'0'))?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    #[test]
    fn native_descriptors_do_not_survive_exec_in_either_path() {
        for hook in [close_on_exec, proc_close_on_exec] {
            let file = std::fs::File::open("/dev/null").unwrap();
            // Model a descriptor opened by the native library without CLOEXEC,
            // well above stdio and the child's pipes. Parent must retain it.
            let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 512) };
            assert!(fd >= 512);
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) }, 0);
            let mut command = std::process::Command::new("/bin/sh");
            command.args([
                "-c",
                &format!(
                    "test ! -e /proc/self/fd/{} || exit 91; echo child-ready",
                    fd.as_raw_fd()
                ),
            ]);
            // SAFETY: both hooks only use allocation-free system calls.
            unsafe { command.pre_exec(hook) };
            let output = command.output().unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"child-ready\n");
            assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) }, 0);

            // Marking Rust's exec-error pipe CLOEXEC must preserve spawn errors.
            let mut missing = std::process::Command::new("/no-such-luna-client");
            unsafe { missing.pre_exec(hook) };
            assert_eq!(missing.spawn().unwrap_err().kind(), io::ErrorKind::NotFound);
        }
    }

    #[test]
    fn descriptor_names_are_bounded_decimal_integers() {
        assert_eq!(descriptor_number(b"512\0padding"), Some(512));
        assert_eq!(descriptor_number(b"0\0"), Some(0));
        for name in [
            b".\0".as_slice(),
            b"..\0",
            b"\0",
            b"-1\0",
            b"2147483648\0",
            b"3",
        ] {
            assert_eq!(descriptor_number(name), None);
        }
    }
}
