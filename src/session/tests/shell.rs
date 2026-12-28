use super::*;

#[test]
fn replacement_shell_running_a_script_is_busy() {
    let directory = TestDirectory::new();
    std::fs::copy("/bin/bash", directory.0.join("bash")).unwrap();
    let mut session = start(
        1,
        &directory.0,
        r#"read request; exec ./bash -c "printf '\033]9;ready\007'; read answer""#,
    );
    session.send_text("run", true).unwrap();
    wait_for(|| notification(&mut session, "ready"));
    assert!(session.busy_for_close());
}

#[test]
fn returning_to_the_original_shell_with_a_script_is_busy() {
    let directory = TestDirectory::new();
    std::fs::copy("/bin/bash", directory.0.join("bash")).unwrap();
    std::fs::write(
        directory.0.join("script"),
        r#"printf '\033]9;replaced\007'; read request
exec /bin/sh -c "printf '\033]9;returned\007'; read answer""#,
    )
    .unwrap();
    let mut session = start(1, &directory.0, "read request; exec ./bash script");
    session.send_text("run", true).unwrap();
    wait_for(|| notification(&mut session, "replaced"));
    assert!(session.busy_for_close());
    session.send_text("run", true).unwrap();
    wait_for(|| notification(&mut session, "returned"));
    assert!(session.busy_for_close());
}

/// A directory with its own shell binary and startup file. Running
/// `HOME=$PWD exec ./bash -i` there replaces the pane's shell.
fn replacement(startup: &str) -> TestDirectory {
    let directory = TestDirectory::new();
    std::fs::copy("/bin/bash", directory.0.join("bash")).unwrap();
    std::fs::write(directory.0.join(".bashrc"), startup).unwrap();
    directory
}

#[test]
fn interactive_replacement_clears_only_the_previous_shell_command() {
    for early_check in [false, true] {
        let directory = replacement(r"PS1=$'\033]9;ready\007'");
        let mut session = start(
            1,
            &directory.0,
            r"printf '\033]133;C\007\033]9;old\007'; read request; HOME=$PWD exec ./bash -i",
        );
        wait_for(|| notification(&mut session, "old"));
        assert!(session.busy_for_close());
        session.send_text("run", true).unwrap();
        wait_for(|| notification(&mut session, "ready"));
        if early_check {
            assert!(!session.busy_for_close());
        }
        session
            .send_text(r"printf '\033]133;C\007\033]9;new\007'; read answer", true)
            .unwrap();
        wait_for(|| notification(&mut session, "new"));
        assert!(session.busy_for_close());
        assert!(session.engine.semantic_busy());
    }
}

#[test]
fn replacement_startup_command_is_busy_before_the_first_prompt() {
    let rc = "HOME=$PWD exec ./bash -i";
    let inherited = "PROMPT_COMMAND='. ./.bashrc' exec ./bash --norc -i";
    for (script, launch) in [
        (r"printf '\033]9;ready\007'; read request", rc),
        (
            r"printf '\033]133;A\007\033]133;B\007\033]9;ready\007'; read request",
            rc,
        ),
        (
            r"printf '\033]133;A\007\033]133;B\007\033]9;ready\007'; read request",
            inherited,
        ),
        (
            r"printf '\033]133;A\007\033]133;B\007\033]9;ready\007'; read request; printf '\033]133;C\007'",
            rc,
        ),
    ] {
        let directory = replacement(r"printf '\033]133;C\007\033]9;waiting\007'; read answer");
        let mut session = start(1, &directory.0, &format!("{script}; {launch}"));
        wait_for(|| notification(&mut session, "ready"));
        session.send_text("run", true).unwrap();
        wait_for(|| notification(&mut session, "waiting"));
        assert!(session.busy_for_close());
        assert!(session.engine.semantic_busy());
    }
}

#[test]
fn first_command_after_replacement_does_not_inherit_the_previous_owner() {
    let directory = replacement(
        r"PS1=$'\033]133;A\007\033]133;B\007\033]9;prompt\007'
PS0=$'\033]133;C\007\033]9;running\007'",
    );
    let mut session = start(
        1,
        &directory.0,
        r"printf '\033]133;C\007\033]9;old\007'; read request; HOME=$PWD exec ./bash -i",
    );
    wait_for(|| notification(&mut session, "old"));
    session.send_text("run", true).unwrap();
    wait_for(|| notification(&mut session, "prompt"));
    session.send_text("read answer", true).unwrap();
    wait_for(|| notification(&mut session, "running"));
    assert!(session.busy_for_close());
    assert!(session.engine.semantic_busy());
}

#[test]
fn batched_commands_across_exec_remain_busy_with_or_without_prompt_markers() {
    for (prompt, split) in [
        (r"\033]133;A\007\033]133;B\007", false),
        ("plain> ", false),
        ("plain> ", true),
    ] {
        let directory = replacement(&format!(
            r"PS1=$'{prompt}'
PS0=$'\033]133;C\007\033]9;running\007'
"
        ));
        let mut session = start(1, &directory.0, "read request; HOME=$PWD exec ./bash -i");
        if split {
            session.send_text("run", true).unwrap();
            session.send_text("read answer", true).unwrap();
        } else {
            session.send_text("run\rread answer", true).unwrap();
        }
        wait_for(|| notification(&mut session, "running"));
        assert!(session.busy_for_close());
        assert!(session.engine.semantic_busy());
    }
}

#[test]
fn unlinking_the_running_shell_does_not_replace_it() {
    let directory = TestDirectory::new();
    let shell = directory.0.join("shell");
    std::fs::copy("/bin/sh", &shell).unwrap();
    let mut command = Command::new(&shell);
    command.args(["-c", "read answer"]);
    let mut session = TerminalSession::spawn_command(
        1,
        directory.0.clone(),
        CursorStyle::default(),
        &Theme::adwaita(true),
        command,
        None,
        Default::default(),
    )
    .unwrap();
    std::fs::remove_file(shell).unwrap();
    assert!(!session.busy_for_close());
}

#[test]
fn replacing_the_shell_keeps_the_same_pid_but_marks_the_pane_busy() {
    let directory = TestDirectory::new();
    let mut session = start(
        1,
        &directory.0,
        r"printf '\033]9;ready\007'; read request; exec sleep 10",
    );
    wait_for(|| notification(&mut session, "ready"));
    assert!(!session.busy());
    session.send_text("run", true).unwrap();
    session.poll();
    let exe = format!("/proc/{}/exe", session.pid.unwrap());
    wait_for(|| std::fs::read_link(&exe).is_ok_and(|path| path.ends_with("sleep")));
    assert!(session.busy_for_close());
    assert_eq!(session.foreground_pid(), session.pid);
}

#[test]
fn a_shell_that_cannot_execute_is_a_launch_error() {
    use std::os::unix::fs::PermissionsExt;
    let directory = TestDirectory::new();
    let shell = directory.0.join("shell");
    std::fs::write(&shell, "#!/no-such-interpreter\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Only exec finds the missing interpreter, so this also proves that spawning waits for exec.
    let result = TerminalSession::spawn_command(
        1,
        directory.0.clone(),
        CursorStyle::default(),
        &Theme::adwaita(true),
        Command::new(&shell),
        None,
        Default::default(),
    );
    let error = result.err().expect("The launch succeeded").to_string();
    assert!(error.contains(shell.to_str().unwrap()), "{error}");
}

#[test]
fn shells_do_not_inherit_descriptors() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let directory = TestDirectory::new();
    // Unlike descriptors that Rust opens, this one stays open across exec.
    let leaked = unsafe { OwnedFd::from_raw_fd(libc::dup(2)) };
    let mut session = start(
        1,
        &directory.0,
        r#"for fd in /proc/$$/fd/*; do
    case ${fd##*/} in [012]) ;; *) [ -e "$fd" ] && printf 'LEAKED %s\n' "$fd" ;; esac
done; printf '\033]9;listed\007'; read answer"#,
    );
    wait_for(|| notification(&mut session, "listed"));
    let text = session.text().unwrap();
    assert!(!text.contains("LEAKED"), "{text}");
    drop(leaked);
}
