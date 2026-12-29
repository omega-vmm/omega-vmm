//! `guest-agent` in a guest, for what only one shows: users, and its vsock.
//! crates/guest-client tests the rest without.

use anyhow::Result;
use e2e_harness::Vm;
use guest_client::{ClientError, Start, Status, User};
use std::io::Write;

#[test]
fn a_process_is_a_users_and_outlives_who_started_it() -> Result<()> {
    let vm = Vm::boot("")?;
    let agent = vm.agent();
    let process = agent.start(Start {
        command: ["sh", "-c", "id -u; id -g; id -G; cat"]
            .map(str::to_owned)
            .into(),
        user: Some(User {
            uid: 1000,
            gid: 1001,
        }),
        stdin: true,
        ..Start::default()
    })?;
    let mut out = Vec::new();
    while !out.ends_with(b"1001\n1001\n") {
        out.clear();
        let status = agent.peek(process, [0, 0], &mut out, &mut Vec::new())?;
        assert_eq!(status, Status::Running);
    }
    assert_eq!(out, b"1000\n1001\n1001\n");

    let data = vec![b'x'; 1 << 20];
    let mut input = agent.input(process)?;
    input.write_all(&data)?;
    input.close()?;
    let from = out.len() as u64;
    out.clear();
    let status = agent.follow(process, [from, 0], &mut out, &mut Vec::new())?;
    assert_eq!(status, Status::Exited(0));
    assert!(out == data, "{} bytes back, or others", out.len());

    // A user has the rights of its own, and no more.
    let refused = agent.run(Start {
        command: vec!["reboot".to_owned(), "-f".to_owned()],
        user: Some(User {
            uid: 1000,
            gid: 1000,
        }),
        ..Start::default()
    })?;
    assert_ne!(refused.status, Status::Exited(0));
    let unheard = agent.forward("127.0.0.1:1");
    assert!(matches!(unheard, Err(ClientError::Refused(_))));
    vm.power_off()
}
