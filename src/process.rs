//! Process groups of the commands and servers this crate starts.

use tokio::process::{Child, Command};

/// Starts the command as the leader of a process group of its own, which the
/// guard kills.
pub(crate) fn spawn_in_group(command: &mut Command) -> std::io::Result<(Child, KillGroupOnDrop)> {
    let child = command.process_group(0).kill_on_drop(true).spawn()?;
    let group = KillGroupOnDrop(child.id());
    Ok((child, group))
}

/// Kills the process group when dropped while armed, with everything the
/// process started that stayed in it.
pub(crate) struct KillGroupOnDrop(pub(crate) Option<u32>);

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_group(pid);
        }
    }
}

pub(crate) fn kill_group(pid: u32) {
    if let Ok(group) = libc::pid_t::try_from(pid)
        && group > 1
    {
        // SAFETY: killpg takes two integers and touches no memory of ours;
        // POSIX leaves a group of 0 or 1 undefined, which the check above rules out.
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
}
