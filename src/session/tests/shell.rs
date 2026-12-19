use super::*;
use std::os::unix::fs::MetadataExt;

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
fn interactive_replacement_clears_only_the_previous_shell_command() {
    let directory = TestDirectory::new();
    std::fs::copy("/bin/bash", directory.0.join("bash")).unwrap();
    for (delay_read, early_check) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut session = start(
            1,
            &directory.0,
            r"while [ ! -e emit ]; do sleep .01; done
                  printf '\033]133;C\007\033]9;old\007'
                  while [ ! -e go ]; do sleep .01; done
                  export PS1=$(printf '\033]9;ready\007')
                  exec ./bash --rcfile /dev/null -i",
        );
        let emit = directory.0.join("emit");
        let go = directory.0.join("go");
        std::fs::write(&emit, []).unwrap();
        if !delay_read {
            wait_for(|| notification(&mut session, "old"));
            assert!(session.engine.semantic_busy());
        }
        std::fs::write(&go, []).unwrap();
        let bash = std::fs::metadata(directory.0.join("bash")).unwrap();
        wait_for(|| {
            std::fs::metadata(format!("/proc/{}/exe", session.pid.unwrap()))
                .is_ok_and(|exe| (exe.dev(), exe.ino()) == (bash.dev(), bash.ino()))
        });
        std::fs::remove_file(emit).unwrap();
        std::fs::remove_file(go).unwrap();
        wait_for(|| notification(&mut session, "ready"));
        if early_check {
            session.send_text("echo hello", true).unwrap();
            wait_for(|| notification(&mut session, "ready"));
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
    let directory = TestDirectory::new();
    std::fs::copy("/bin/bash", directory.0.join("bash")).unwrap();
    std::fs::write(
        directory.0.join("rc"),
        r"printf '\033]133;C\007\033]9;waiting\007'; read answer",
    )
    .unwrap();
    for (read, launch) in [
        ("read", "exec ./bash --rcfile ./wrapper-rc -i"),
        ("read -e", "exec ./bash --rcfile ./wrapper-rc -i"),
        (
            "read -e",
            "export PROMPT_COMMAND='source ./wrapper-rc'; exec ./bash --norc -i",
        ),
        (
            "read -e",
            "export ENV=./wrapper-rc POSIXLY_CORRECT=1; exec ./bash --norc -i",
        ),
        (
            "read -e",
            "exec env ENV=./wrapper-rc SHELLOPTS=posix ./bash --norc -i",
        ),
        (
            "read -e",
            "export PS1='$(source ./wrapper-rc >&2)'; exec ./bash --norc -i",
        ),
    ] {
        std::fs::write(directory.0.join("wrapper-rc"), format!(
                r#"printf '\033]133;C\007\033]9;waiting\007'; {read} answer; printf '\033]9;got-%s\007' "$answer""#
            )).unwrap();
        let mut wrapper = start(
            1,
            &directory.0,
            &format!("while [ ! -e go ]; do sleep .01; done; {launch}"),
        );
        std::fs::write(directory.0.join("go"), []).unwrap();
        wait_for(|| notification(&mut wrapper, "waiting"));
        if read == "read -e" {
            wait_for(|| {
                wrapper
                    .pty_local_flags()
                    .is_some_and(|flags| flags & (libc::ICANON | libc::ECHO) == 0)
            });
        }
        assert!(wrapper.busy_for_close());
        assert!(wrapper.engine.semantic_busy());
        wrapper.send_text("probe", true).unwrap();
        wait_for(|| notification(&mut wrapper, "got-probe"));
        std::fs::remove_file(directory.0.join("go")).unwrap();
    }

    for script in [
        r"printf '\033]9;ready\007'; read request; exec ./bash --rcfile ./rc -i",
        r"printf '\033]133;A\007\033]133;B\007\033]9;ready\007'; read request; exec ./bash --rcfile ./rc -i",
        r"printf '\033]133;A\007\033]133;B\007\033]9;ready\007'; read request; printf '\033]133;C\007'; exec ./bash --rcfile ./rc -i",
    ] {
        let mut session = start(1, &directory.0, script);
        wait_for(|| notification(&mut session, "ready"));
        session.send_text("run", true).unwrap();
        wait_for(|| notification(&mut session, "waiting"));
        assert!(session.busy_for_close());
        assert!(session.engine.semantic_busy());
    }
}

#[test]
fn first_command_after_replacement_does_not_inherit_the_previous_owner() {
    let directory = TestDirectory::new();
    std::fs::copy("/bin/bash", directory.0.join("bash")).unwrap();
    std::fs::write(
        directory.0.join("rc"),
        r"PS1=$'\033]133;A\007\033]133;B\007\033]9;prompt\007'
PS0=$'\033]133;C\007\033]9;running\007'",
    )
    .unwrap();
    let mut session = start(
        1,
        &directory.0,
        r"printf '\033]133;C\007\033]9;old\007'; read request; exec ./bash --rcfile ./rc -i",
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
        let directory = TestDirectory::new();
        std::fs::copy("/bin/bash", directory.0.join("bash")).unwrap();
        std::fs::write(
            directory.0.join("rc"),
            format!(
                r"PS1=$'{prompt}'
PS0=$'\033]133;C\007\033]9;running\007'
"
            ),
        )
        .unwrap();
        let mut session = start(
            1,
            &directory.0,
            "read request; exec ./bash --rcfile ./rc -i",
        );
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
    let mut command = CommandBuilder::new(&shell);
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
