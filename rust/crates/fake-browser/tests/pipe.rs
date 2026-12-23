//! The stub as the server starts it with a pipe.

use command_fds::{CommandFdExt as _, FdMapping};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

#[test]
fn it_answers_over_a_pipe_and_leaves_when_that_closes() {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_fake-browser"));
    command
        .arg("--remote-debugging-pipe")
        .stderr(Stdio::piped())
        .fd_mappings(vec![
            FdMapping {
                parent_fd: theirs.try_clone().unwrap().into(),
                child_fd: 3,
            },
            FdMapping {
                parent_fd: theirs.into(),
                child_fd: 4,
            },
        ])
        .unwrap();
    let child = command.spawn().unwrap();
    drop(command);

    let mut replies = BufReader::new(ours.try_clone().unwrap());
    for (id, method, expected) in [
        (1, "Browser.getVersion", "HeadlessChrome/"),
        (2, "Target.createBrowserContext", "browserContextId"),
    ] {
        write!(
            ours,
            "{{\"id\":{id},\"method\":\"{method}\",\"params\":{{}}}}\0"
        )
        .unwrap();
        let mut reply = Vec::new();
        replies.read_until(0, &mut reply).unwrap();
        let reply = String::from_utf8(reply).unwrap();
        assert!(reply.contains(expected), "{reply}");
        assert!(reply.starts_with(&format!("{{\"id\":{id},")), "{reply}");
    }
    drop((ours, replies));
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}
