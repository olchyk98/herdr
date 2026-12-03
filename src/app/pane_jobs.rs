//! Commands running in named plain panes, for the sidebar's panes list.
//!
//! A pane the user named (rename pane box) that runs no agent is listed in the
//! sidebar like an agent: working while a command runs in its foreground,
//! done when the command ended and the pane has not been looked at since,
//! idle once seen. Herdr reads the pane's foreground process group on a short
//! poll. The exit code is not known, so a failed command looks like any other.
//!
//! The server only reports working or idle plus a completion, like it does
//! for agents; each client works out done-until-seen from what it showed.

use std::time::{Duration, Instant};

use crate::api::schema::AgentStatus;
use crate::layout::PaneId;
use crate::terminal::{ShellJob, TerminalId};

pub(crate) const PANE_JOB_POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_COMMAND_CHARS: usize = 80;

/// A named plain pane as the sidebar lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellPaneRow {
    pub name: String,
    pub status: AgentStatus,
    /// The running or last command; clients show it while working or done.
    pub command: Option<String>,
    pub state_change_seq: u64,
    /// The sequence of the command's end, once it ended.
    pub completion_seq: Option<u64>,
}

pub(crate) fn is_named_shell(terminal: &crate::terminal::TerminalState) -> bool {
    terminal.manual_label.is_some() && !terminal.is_agent_terminal()
}

fn shell_pane_row(name: String, job: Option<&ShellJob>) -> ShellPaneRow {
    ShellPaneRow {
        name,
        status: if job.is_some_and(|job| job.running) {
            AgentStatus::Working
        } else {
            AgentStatus::Idle
        },
        command: job.map(|job| job.command.clone()),
        state_change_seq: job.map_or(0, |job| job.state_change_seq),
        completion_seq: job
            .filter(|job| !job.running)
            .map(|job| job.state_change_seq),
    }
}

/// `dd if=/dev/zero of=x` from a process's argv, the program by its basename.
fn command_text(job: &crate::platform::ForegroundJob) -> Option<String> {
    let process = job.processes.first()?;
    let mut parts = process
        .argv
        .clone()
        .filter(|argv| !argv.is_empty())
        .unwrap_or_else(|| vec![process.name.clone()]);
    let program = std::path::Path::new(&parts[0])
        .file_name()
        .map(|name| name.to_string_lossy().trim_start_matches('-').to_string())
        .unwrap_or_default();
    parts[0] = if program.is_empty() {
        process.name.clone()
    } else {
        program
    };
    let text = parts.join(" ");
    Some(if text.chars().count() > MAX_COMMAND_CHARS {
        let mut cut = text.chars().take(MAX_COMMAND_CHARS - 1).collect::<String>();
        cut.push('…');
        cut
    } else {
        text
    })
}

/// The next job of a named plain pane from what runs in its foreground now
/// (`None`: the shell is at its prompt), or `None` when nothing changed.
fn next_shell_job(
    current: Option<&ShellJob>,
    foreground_group: Option<u32>,
    seq: u64,
    command_for: impl FnOnce(u32) -> Option<String>,
) -> Option<ShellJob> {
    match (foreground_group, current) {
        (Some(group), Some(job)) if job.running && job.process_group_id == group => None,
        (Some(group), _) => Some(ShellJob {
            process_group_id: group,
            command: command_for(group).unwrap_or_else(|| "command".to_string()),
            running: true,
            state_change_seq: seq,
        }),
        (None, Some(job)) if job.running => Some(ShellJob {
            running: false,
            state_change_seq: seq,
            ..job.clone()
        }),
        (None, _) => None,
    }
}

impl super::App {
    /// The sidebar row of a pane the user named that runs no agent.
    pub(crate) fn shell_pane_row(&self, ws_idx: usize, pane_id: PaneId) -> Option<ShellPaneRow> {
        let pane = self.state.workspaces.get(ws_idx)?.pane_state(pane_id)?;
        let terminal = self.state.terminals.get(&pane.attached_terminal_id)?;
        if !is_named_shell(terminal) {
            return None;
        }
        Some(shell_pane_row(
            terminal.manual_label.clone()?,
            terminal.shell_job.as_ref(),
        ))
    }

    pub(crate) fn next_pane_job_poll_deadline(&self) -> Option<Instant> {
        let any_named_shell = self.state.terminals.values().any(is_named_shell);
        any_named_shell.then(|| {
            self.last_pane_job_poll
                .map_or_else(Instant::now, |last| last + PANE_JOB_POLL_INTERVAL)
        })
    }

    /// Reads the foreground of every named plain pane when the poll is due.
    /// True when a pane's sidebar row changed.
    pub(crate) fn poll_pane_jobs(&mut self, now: Instant) -> bool {
        if self
            .last_pane_job_poll
            .is_some_and(|last| now < last + PANE_JOB_POLL_INTERVAL)
        {
            return false;
        }
        self.last_pane_job_poll = Some(now);

        let panes: Vec<(usize, PaneId, TerminalId)> = self
            .state
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(ws_idx, workspace)| {
                workspace.tabs.iter().flat_map(move |tab| {
                    tab.panes.iter().map(move |(pane_id, pane)| {
                        (ws_idx, *pane_id, pane.attached_terminal_id.clone())
                    })
                })
            })
            .collect();

        let mut changed = false;
        for (ws_idx, pane_id, terminal_id) in panes {
            let next_seq = self.state.next_agent_state_change_seq + 1;
            let Some(terminal) = self.state.terminals.get_mut(&terminal_id) else {
                continue;
            };
            if !is_named_shell(terminal) {
                changed |= terminal.shell_job.take().is_some();
                continue;
            }
            let foreground_group = self
                .terminal_runtimes
                .get(&terminal_id)
                .and_then(|runtime| runtime.foreground_job_group());
            let Some(job) = next_shell_job(
                terminal.shell_job.as_ref(),
                foreground_group,
                next_seq,
                |group| {
                    crate::detect::foreground_group_leader_job(group)
                        .as_ref()
                        .and_then(command_text)
                },
            ) else {
                continue;
            };
            terminal.shell_job = Some(job);
            self.state.next_agent_state_change_seq = next_seq;
            changed = true;
            self.emit_pane_updated(ws_idx, pane_id);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(group: u32, command: &str, running: bool, seq: u64) -> ShellJob {
        ShellJob {
            process_group_id: group,
            command: command.into(),
            running,
            state_change_seq: seq,
        }
    }

    #[test]
    fn a_command_starting_in_the_foreground_makes_the_pane_work() {
        let next = next_shell_job(None, Some(42), 1, |_| Some("dd if=/dev/zero".into()));
        assert_eq!(next, Some(job(42, "dd if=/dev/zero", true, 1)));
    }

    #[test]
    fn the_same_running_command_changes_nothing() {
        let current = job(42, "dd", true, 1);
        assert_eq!(next_shell_job(Some(&current), Some(42), 2, |_| None), None);
    }

    #[test]
    fn the_shell_back_at_its_prompt_ends_the_command_and_keeps_its_text() {
        let current = job(42, "dd", true, 1);
        assert_eq!(
            next_shell_job(Some(&current), None, 2, |_| None),
            Some(job(42, "dd", false, 2))
        );
        let ended = job(42, "dd", false, 2);
        assert_eq!(next_shell_job(Some(&ended), None, 3, |_| None), None);
    }

    #[test]
    fn a_new_command_replaces_the_previous_one() {
        let current = job(42, "dd", false, 2);
        assert_eq!(
            next_shell_job(Some(&current), Some(43), 3, |_| Some("bun dev".into())),
            Some(job(43, "bun dev", true, 3))
        );
    }

    #[test]
    fn a_row_works_while_running_and_completes_when_the_command_ends() {
        let running = shell_pane_row("copy".into(), Some(&job(1, "dd", true, 5)));
        assert_eq!(running.status, AgentStatus::Working);
        assert_eq!(running.command.as_deref(), Some("dd"));
        assert_eq!(
            (running.state_change_seq, running.completion_seq),
            (5, None)
        );

        let ended = shell_pane_row("copy".into(), Some(&job(1, "dd", false, 6)));
        assert_eq!(ended.status, AgentStatus::Idle);
        assert_eq!(ended.command.as_deref(), Some("dd"));
        assert_eq!((ended.state_change_seq, ended.completion_seq), (6, Some(6)));

        let never_ran = shell_pane_row("copy".into(), None);
        assert_eq!(never_ran.status, AgentStatus::Idle);
        assert_eq!((never_ran.command, never_ran.completion_seq), (None, None));
    }

    #[test]
    fn command_text_uses_the_program_basename_and_caps_its_length() {
        let job = |argv: Vec<&str>| crate::platform::ForegroundJob {
            process_group_id: 1,
            processes: vec![crate::platform::ForegroundProcess {
                pid: 1,
                name: "dd".into(),
                argv0: None,
                argv: Some(argv.into_iter().map(str::to_string).collect()),
                cmdline: None,
            }],
        };
        assert_eq!(
            command_text(&job(vec!["/bin/dd", "if=/dev/zero", "of=out"])).as_deref(),
            Some("dd if=/dev/zero of=out")
        );
        let long = "x".repeat(200);
        let text = command_text(&job(vec!["/usr/bin/cat", &long])).unwrap();
        assert_eq!(text.chars().count(), MAX_COMMAND_CHARS);
        assert!(text.ends_with('…'));
    }
}
