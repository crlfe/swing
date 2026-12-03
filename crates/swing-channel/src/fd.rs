use tokio::process::Command;

/// Pass `fd` to `cmd` as file descriptor 3, clearing `FD_CLOEXEC` so it
/// survives exec. If the fd is already 3, clear the flag in place instead of
/// duplicating it.
pub fn pass_as_3(cmd: &mut Command, fd: i32) {
    unsafe {
        cmd.pre_exec(move || {
            let rc = if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, 3)
            };
            if rc == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
