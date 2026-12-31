use super::WAIT;
use anyhow::{Context, Result, bail};
use rustix::{
    event::{PollFd, PollFlags, poll},
    io::Errno,
    process::{Pid, Signal, kill_process},
    pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt},
    termios::{Winsize, tcgetattr, tcsetwinsize},
};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::process::CommandExt,
    time::Instant,
};
use tokio::{
    process::{Child, Command},
    time::timeout,
};

pub(super) struct Terminal {
    child: Child,
    master: File,
    slave: File,
    original: String,
    parser: vt100::Parser,
}

fn set_size(tty: &File, columns: u16, rows: u16) -> Result<()> {
    tcsetwinsize(
        tty,
        Winsize {
            ws_col: columns,
            ws_row: rows,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok(())
}

impl Terminal {
    pub(super) fn start(mut cmd: Command, columns: u16, rows: u16) -> Result<Self> {
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let master = File::from(openpt(flags)?);
        unlockpt(&master)?;
        let slave = File::from(ioctl_tiocgptpeer(&master, flags)?);
        set_size(&slave, columns, rows)?;
        // rustix exposes the full termios state via Debug but does not implement Eq.
        let original = format!("{:?}", tcgetattr(&slave)?);
        // Keep Crossterm from querying the test runner's controlling terminal.
        cmd.as_std_mut().setsid(true);
        let child = cmd
            .env("TERM", "xterm-256color")
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave.try_clone()?)
            .spawn()?;
        Ok(Self {
            child,
            master,
            slave,
            original,
            parser: vt100::Parser::new(rows, columns, 0),
        })
    }

    pub(super) fn resize(&mut self, columns: u16, rows: u16) -> Result<()> {
        set_size(&self.slave, columns, rows)?;
        self.parser.screen_mut().set_size(rows, columns);
        let pid = Pid::from_raw(self.child.id().context("CLI exited")? as i32).unwrap();
        kill_process(pid, Signal::WINCH)?;
        Ok(())
    }

    pub(super) fn send(&self, keys: &str) -> Result<()> {
        (&self.master).write_all(keys.as_bytes())?;
        Ok(())
    }

    fn wait_for(&mut self, parts: &[&str], interactive: bool) -> Result<()> {
        let mut buf = [0; 8192];
        let start = Instant::now();
        while let Some(left) = WAIT.checked_sub(start.elapsed()) {
            // A blocking read on a PTY can outlive a cancelled Tokio task.
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            match poll(&mut fds, Some(&left.try_into()?)) {
                Ok(0) => break,
                Err(Errno::INTR) => continue,
                Err(err) => return Err(err.into()),
                Ok(_) => (),
            }
            let n = self.master.read(&mut buf)?;
            self.parser.process(&buf[..n]);
            let screen = self.parser.screen();
            let text = screen.contents();
            if screen.alternate_screen() == interactive
                && screen.bracketed_paste() == interactive
                && (screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None) == interactive
                && (screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr)
                    == interactive
                && parts.iter().all(|part| text.contains(part))
            {
                return Ok(());
            }
        }
        bail!(
            "Waiting for {parts:?} on terminal:\n{}",
            self.parser.screen().contents()
        )
    }

    pub(super) fn expect(&mut self, parts: &[&str]) -> Result<()> {
        self.wait_for(parts, true)
    }

    pub(super) fn assert_absent(&self, text: &str) {
        assert!(
            !self.parser.screen().contents().contains(text),
            "Unexpected terminal text: {text}"
        );
    }

    fn assert_restored(&self) -> Result<()> {
        assert_eq!(format!("{:?}", tcgetattr(&self.slave)?), self.original);
        Ok(())
    }

    pub(super) fn expect_editor(&mut self) -> Result<()> {
        self.wait_for(&["editing-draft"], false)?;
        self.assert_restored()
    }

    pub(super) async fn hang_up(mut self) -> Result<()> {
        // No controlling terminal: closing the master gives EOF without SIGHUP.
        drop(self.master);
        let status = timeout(WAIT, self.child.wait()).await??;
        assert!(status.success(), "{status}");
        Ok(())
    }

    pub(super) async fn quit(mut self) -> Result<()> {
        self.send("\x04")?;
        self.wait_for(&[], false)?;
        assert!(timeout(WAIT, self.child.wait()).await??.success());
        self.assert_restored()
    }
}
