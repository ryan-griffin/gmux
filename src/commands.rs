//! Follow a shell's commands closely enough to wait for one of them.
//!
//! `CommandState` describes the pane to clients. Several commands can come and go in
//! one PTY read, and a terminal reset clears that state, so waits need this record.
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

/// How long a submitted line has to start a command, or to finish at a continuation prompt.
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a new prompt can precede the command of the line submitted before it. Zsh
/// themes redraw the prompt at any time.
const REDRAW_GRACE: Duration = Duration::from_secs(1);
/// How long to wait for the input marker, which some integrations never send.
const INPUT_GRACE: Duration = Duration::from_millis(100);

/// A shell marker, from any screen.
pub(crate) enum Marker {
    Prompt,
    Input,
    Start,
    End(Option<i32>),
    /// The shell asks for the rest of an unfinished line.
    Continuation,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    /// No marker has arrived.
    #[default]
    Unknown,
    /// The prompt accepts input from this time on.
    Prompt {
        ready: Instant,
        /// The input marker arrived, so the prompt is complete.
        complete: bool,
    },
    /// A command started, and no prompt has followed. Its status can still change.
    Running,
}

/// An input line whose command has not started.
#[derive(Clone, Copy)]
struct Submitted {
    until: Instant,
    /// A new prompt followed it.
    prompted: bool,
}

/// What the shell is doing, with the time when that can change without a new marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    Unknown,
    Idle {
        ready: Instant,
    },
    /// A submitted line can still start a command.
    Submitted {
        until: Instant,
    },
    /// The shell keeps asking for the rest of a line.
    Unfinished,
    Running,
}

#[derive(Default)]
pub(crate) struct CommandTracker {
    phase: Phase,
    last_status: Option<i32>,
    submitted: Cell<Option<Submitted>>,
    /// When a submitted line met a continuation prompt, or gained another line there.
    continued: Cell<Option<Instant>>,
    completed: Option<Option<i32>>,
}

impl CommandTracker {
    pub(crate) fn marker(&mut self, marker: Marker, now: Instant) {
        match marker {
            Marker::Prompt => self.prompt(now),
            // It also follows a continuation prompt, which is not a new prompt.
            Marker::Input if self.continued.get().is_some() => {}
            Marker::Input => {
                let ready = match self.phase {
                    Phase::Prompt { ready, .. } => ready.min(now),
                    _ => {
                        self.prompt(now);
                        now
                    }
                };
                self.phase = Phase::Prompt {
                    ready,
                    complete: true,
                };
            }
            Marker::Start => {
                self.phase = Phase::Running;
                self.last_status = None;
                self.submitted.set(None);
                self.continued.set(None);
            }
            // Repeated reports can correct the first one. Bash reports the end of a
            // line that started nothing, such as a syntax error, too.
            Marker::End(status) => {
                self.last_status = status;
                self.continued.set(None);
            }
            Marker::Continuation => {
                // Prompts of several lines use the same marker after their first line,
                // also when they are redrawn on Enter.
                let complete = matches!(self.phase, Phase::Prompt { complete: true, .. });
                if self
                    .submitted
                    .get()
                    .is_some_and(|line| complete || !line.prompted)
                    || self.phase == Phase::Running
                {
                    self.continued.set(Some(now));
                }
            }
        }
    }

    fn prompt(&mut self, now: Instant) {
        if self.phase == Phase::Running {
            self.completed.get_or_insert(self.last_status);
        }
        self.phase = Phase::Prompt {
            ready: now + INPUT_GRACE,
            complete: false,
        };
        self.continued.set(None);
        if let Some(line) = self.submitted.get()
            && !line.prompted
        {
            self.submitted.set(Some(Submitted {
                until: now + REDRAW_GRACE,
                prompted: true,
            }));
        }
    }

    /// Note that Enter reached the shell. A running command reads its own input.
    pub(crate) fn submit(&self, now: Instant) {
        let continued = self.continued.get().is_some();
        if continued {
            self.continued.set(Some(now));
        }
        if self.phase != Phase::Running || continued {
            self.submitted.set(Some(Submitted {
                until: now + START_TIMEOUT,
                prompted: false,
            }));
        }
    }

    /// Another shell replaced the one that ran a command.
    pub(crate) fn replaced(&mut self) {
        if self.phase == Phase::Running {
            self.completed.get_or_insert(None);
            self.phase = Phase::Unknown;
            self.last_status = None;
            self.continued.set(None);
        }
    }

    pub(crate) fn activity(&self, now: Instant) -> Activity {
        if let Some(since) = self.continued.get() {
            let until = since + START_TIMEOUT;
            return if now < until {
                Activity::Submitted { until }
            } else {
                Activity::Unfinished
            };
        }
        match (self.phase, self.submitted.get()) {
            (Phase::Unknown, _) => Activity::Unknown,
            (Phase::Running, _) => Activity::Running,
            (Phase::Prompt { .. }, Some(line)) if now < line.until => {
                Activity::Submitted { until: line.until }
            }
            (Phase::Prompt { ready, .. }, _) => Activity::Idle { ready },
        }
    }

    /// The status of the last command, once the shell has reported one.
    pub(crate) fn last_status(&self) -> Option<i32> {
        self.last_status
    }

    /// Record the next completion for a new wait. Waits on a pane all end with the same
    /// command, so one record serves them. Settle earlier waits first.
    pub(crate) fn watch(&mut self) {
        self.completed = None;
    }

    /// The first command to finish since `watch`, with its status if it reported one.
    pub(crate) fn completed(&self) -> Option<Option<i32>> {
        self.completed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Marker::*;

    const MS: Duration = Duration::from_millis(1);

    fn idle(now: Instant) -> CommandTracker {
        let mut commands = CommandTracker::default();
        commands.marker(Prompt, now);
        commands.marker(Input, now);
        commands
    }

    fn mark(
        commands: &mut CommandTracker,
        now: Instant,
        markers: impl IntoIterator<Item = Marker>,
    ) {
        for marker in markers {
            commands.marker(marker, now);
        }
    }

    #[test]
    fn the_first_watched_command_keeps_its_corrected_status_when_another_follows() {
        let now = Instant::now();
        let mut commands = idle(now);
        commands.submit(now);
        commands.watch();
        // All of this can arrive in one read. The second command was typed ahead.
        mark(
            &mut commands,
            now,
            [Start, Start, End(Some(1)), End(Some(3))],
        );
        assert_eq!(commands.completed(), None, "The status can still change");
        mark(
            &mut commands,
            now,
            [Prompt, Input, Start, End(Some(4)), Prompt],
        );
        assert_eq!(commands.completed(), Some(Some(3)));
        assert_eq!(commands.last_status(), Some(4));
        commands.watch();
        assert_eq!(commands.completed(), None);
    }

    #[test]
    fn a_submitted_line_may_start_after_a_redraw_but_not_much_later() {
        let now = Instant::now();
        let mut commands = idle(now);
        commands.submit(now);
        assert_eq!(
            commands.activity(now),
            Activity::Submitted {
                until: now + START_TIMEOUT
            }
        );
        // An empty line, a syntax error, or a redraw. More redraws gain no time.
        mark(&mut commands, now + 10 * MS, [End(Some(2)), Prompt, Input]);
        mark(&mut commands, now + 500 * MS, [Prompt, Input]);
        let until = now + 10 * MS + REDRAW_GRACE;
        assert_eq!(commands.activity(until - MS), Activity::Submitted { until });
        assert!(matches!(commands.activity(until), Activity::Idle { .. }));
        assert_eq!(commands.completed(), None);
        assert_eq!(commands.last_status(), Some(2));
        commands.submit(until);
        mark(&mut commands, until, [Prompt, Start]);
        assert_eq!(commands.activity(until), Activity::Running);
    }

    #[test]
    fn continuation_prompts_differ_from_later_lines_of_a_prompt() {
        let now = Instant::now();
        let mut commands = idle(now);
        mark(&mut commands, now, [Prompt, Continuation, Input]);
        assert_eq!(commands.activity(now), Activity::Idle { ready: now });
        commands.submit(now);
        mark(&mut commands, now, [Continuation, Input]);
        assert_eq!(commands.activity(now + START_TIMEOUT), Activity::Unfinished);
        // The rest of the line, after which Bash runs the whole of it.
        let later = now + START_TIMEOUT;
        commands.submit(later);
        assert!(matches!(
            commands.activity(later),
            Activity::Submitted { .. }
        ));
        mark(&mut commands, later, [Start]);
        assert_eq!(commands.activity(later), Activity::Running);
        // Bash ran the first line of a paste and wants the rest of the second.
        commands.watch();
        mark(&mut commands, later, [Continuation, Input]);
        assert_eq!(
            commands.activity(later + START_TIMEOUT),
            Activity::Unfinished
        );
        assert_eq!(commands.completed(), None);
        mark(&mut commands, later, [Prompt]);
        assert_eq!(commands.completed(), Some(None));
    }

    #[test]
    fn a_prompt_redrawn_on_enter_can_precede_a_continuation_prompt() {
        let now = Instant::now();
        let mut commands = idle(now);
        commands.submit(now);
        mark(&mut commands, now, [Prompt, Continuation, Input]);
        assert!(matches!(
            commands.activity(now + REDRAW_GRACE),
            Activity::Idle { .. }
        ));
        mark(&mut commands, now, [Continuation, Input]);
        assert_eq!(commands.activity(now + START_TIMEOUT), Activity::Unfinished);
    }

    #[test]
    fn a_prompt_without_an_input_marker_is_ready_after_a_moment() {
        let now = Instant::now();
        let mut commands = CommandTracker::default();
        assert_eq!(commands.activity(now), Activity::Unknown);
        commands.marker(Prompt, now);
        assert_eq!(
            commands.activity(now),
            Activity::Idle {
                ready: now + INPUT_GRACE
            }
        );
    }

    #[test]
    fn a_nested_shell_or_a_replacement_ends_a_command_without_a_status() {
        let now = Instant::now();
        let mut commands = idle(now);
        mark(&mut commands, now, [End(Some(1)), Start]);
        // Input to a running program is not a command line.
        commands.submit(now);
        mark(&mut commands, now, [Prompt]);
        assert_eq!(commands.completed(), Some(None));
        assert!(matches!(commands.activity(now), Activity::Idle { .. }));
        commands.marker(Start, now);
        commands.watch();
        commands.replaced();
        assert_eq!(commands.completed(), Some(None));
        assert_eq!(commands.activity(now), Activity::Unknown);
    }
}
