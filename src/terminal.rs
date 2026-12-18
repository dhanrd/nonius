//! The terminal normally echoes keystrokes and saves them until Enter.
//! In the dashboard that can overwrite the display and leave text waiting
//! for the shell. Only change these settings when we own the foreground
//! terminal and use it for both input and output.
use nix::sys::signal::{raise, Signal};
use nix::sys::termios::{self, LocalFlags, SetArg, SpecialCharacterIndices::*, Termios};
use nix::unistd::{getpgrp, read, tcgetpgrp};
use std::io::{self, stdin, stdout, IsTerminal};
use std::os::unix::fs::MetadataExt;

pub struct Keyboard {
    original: Termios,
    live: Termios,
}

impl Keyboard {
    pub fn enter() -> io::Result<Option<Self>> {
        if !stdin().is_terminal()
            || !stdout().is_terminal()
            || tcgetpgrp(stdin()).ok() != Some(getpgrp())
            || std::fs::metadata("/proc/self/fd/0")?.rdev()
                != std::fs::metadata("/proc/self/fd/1")?.rdev()
        {
            return Ok(None);
        }
        let original = termios::tcgetattr(stdin())?;
        let mut live = original.clone();
        live.local_flags
            .remove(LocalFlags::ECHO | LocalFlags::ICANON | LocalFlags::ECHONL);
        // The same loop handles probes and keys, so a read must return
        // even when nobody is typing. Handle Ctrl-Z here so we can restore
        // the shell's settings before the process stops. Leave Ctrl-C
        // to the signal handler so the monitor can save open incidents.
        for index in [VMIN, VTIME, VSUSP, VQUIT] {
            live.control_chars[index as usize] = 0;
        }
        termios::tcsetattr(stdin(), SetArg::TCSANOW, &live)?;
        Ok(Some(Self { original, live }))
    }

    pub fn quit(&self) -> io::Result<bool> {
        let mut buf = [0; 4096];
        let n = match read(stdin(), &mut buf) {
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if buf[..n].contains(&b'q') {
            return Ok(true);
        }
        if buf[..n].contains(&26) {
            termios::tcsetattr(stdin(), SetArg::TCSAFLUSH, &self.original)?;
            raise(Signal::SIGSTOP)?;
            if tcgetpgrp(stdin())? != getpgrp() {
                return Ok(true);
            }
            termios::tcsetattr(stdin(), SetArg::TCSAFLUSH, &self.live)?;
        }
        Ok(false)
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        if tcgetpgrp(stdin()).ok() == Some(getpgrp()) {
            let _ = termios::tcsetattr(stdin(), SetArg::TCSAFLUSH, &self.original);
        }
    }
}
