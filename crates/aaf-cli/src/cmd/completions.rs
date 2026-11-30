//! `aaf completions <shell>`: emit ready-to-eval shell completion scripts.

use std::fmt::Write as _;

use serde_json::json;

use crate::ctx::Ctx;
use crate::output::{CmdOutput, CmdResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
}

impl ShellKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ShellKind::Bash => "bash",
            ShellKind::Zsh => "zsh",
            ShellKind::Fish => "fish",
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct CompletionsArgs {
    /// Target shell for the generated completion script.
    #[arg(value_enum)]
    pub shell: ShellKind,
}

/// Every top-level `aaf` subcommand exposed in completions.
pub const SUBCOMMANDS: &[(&str, &str)] = &[
    ("init", "Detect stack, write config, register hook"),
    ("doctor", "Check installation on machine and repo"),
    ("gate", "Run gate and write signed receipt"),
    ("merge", "Verify and merge PR under merge lock"),
    ("approve", "Sign approval for head-locked files"),
    ("board", "Manage task board, dependencies, and freeze"),
    ("run", "Run ready tasks through agent and gate"),
    ("slot", "Run command through heavy-build queue"),
    ("status", "Read-only cost, token, and task overview"),
    ("plan", "Build read-only planning prompt"),
    ("proof", "Record, verify, or show device proofs"),
    ("skills", "List, sync, or match domain skills"),
    ("memory", "Manage structured per-repo cross-task memories"),
    ("telegram", "Run outbound Telegram remote companion"),
    ("executors", "Inspect configured agent executors"),
    ("ui", "Start local web UI dashboard and mobile QR"),
    ("completions", "Generate shell completion scripts"),
    ("gc", "Clean orphaned worktrees, refs, and streams"),
    ("handover", "Build read-only acceptance handover report"),
    ("accounts", "List accounts, pick next, manage cooldowns"),
    ("notify", "Push needs-you alerts to webhook or Telegram"),
    ("repro", "Run manual reproduction command"),
    (
        "report",
        "Print period report of tasks, cost, and cycle time",
    ),
    (
        "setup",
        "Detect agents, register hooks, sync skills, run doctor",
    ),
    ("watchdog", "Run 0-LLM watchdog or manage launchd service"),
];

pub fn run(args: &CompletionsArgs, _ctx: &Ctx) -> CmdResult {
    let script = render_script(args.shell);
    Ok(CmdOutput::ok("ok", script.clone())
        .field("shell", json!(args.shell.as_str()))
        .field("script", json!(script)))
}

/// Generate a standalone completion script for `shell`.
pub fn render_script(shell: ShellKind) -> String {
    match shell {
        ShellKind::Bash => render_bash(),
        ShellKind::Zsh => render_zsh(),
        ShellKind::Fish => render_fish(),
    }
}

fn subcommand_names() -> String {
    SUBCOMMANDS
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(" ")
}

fn render_bash() -> String {
    let cmds = subcommand_names();
    format!(
        r#"# bash completion for aaf — evaluate via: eval "$(aaf completions bash)"
_aaf_completions() {{
    local cur prev cmd
    COMPREPLY=()
    cur="${{COMP_WORDS[COMP_CWORD]}}"
    prev="${{COMP_WORDS[COMP_CWORD-1]}}"

    local commands="{cmds}"
    local global_opts="--json --help --version"

    cmd=""
    local i
    for ((i = 1; i < COMP_CWORD; i++)); do
        case "${{COMP_WORDS[i]}}" in
            --json) ;;
            -*) ;;
            *)
                cmd="${{COMP_WORDS[i]}}"
                break
                ;;
        esac
    done

    if [[ -z "$cmd" ]]; then
        COMPREPLY=( $(compgen -W "$commands $global_opts" -- "$cur") )
        return 0
    fi

    case "$cmd" in
        init)
            COMPREPLY=( $(compgen -W "--force --with-skills --hook-host --host --commit --json --help" -- "$cur") )
            ;;
        gate)
            COMPREPLY=( $(compgen -W "--scoped --full --release --when-idle --idle-wait-secs --json --help" -- "$cur") )
            ;;
        slot)
            COMPREPLY=( $(compgen -W "--label --timeout --exec-timeout --json --help" -- "$cur") )
            ;;
        status)
            COMPREPLY=( $(compgen -W "--all --approval --json --help" -- "$cur") )
            ;;
        board)
            COMPREPLY=( $(compgen -W "add adopt list show ready unblock unfreeze rework cancel done trace import-issues sync-github split dep graph approve-plan undo steer --json --help" -- "$cur") )
            ;;
        accounts)
            COMPREPLY=( $(compgen -W "list next cooldown --json --help" -- "$cur") )
            ;;
        proof)
            COMPREPLY=( $(compgen -W "record verify show --json --help" -- "$cur") )
            ;;
        skills)
            COMPREPLY=( $(compgen -W "list sync match --json --help" -- "$cur") )
            ;;
        memory)
            COMPREPLY=( $(compgen -W "add list show prune --json --help" -- "$cur") )
            ;;
        executors)
            COMPREPLY=( $(compgen -W "list resolve mcp --json --help" -- "$cur") )
            ;;
        ui)
            COMPREPLY=( $(compgen -W "--port --host --key --read-only --qr --open --all --repo --json --help" -- "$cur") )
            ;;
        telegram)
            COMPREPLY=( $(compgen -W "--once --all --repo --send-test --json --help" -- "$cur") )
            ;;
        completions)
            COMPREPLY=( $(compgen -W "bash zsh fish --json --help" -- "$cur") )
            ;;
        run)
            COMPREPLY=( $(compgen -W "--auto --once --auto-merge --land --max-parallel --auto-split --unsandboxed --detach --stop --accept --priority --scope --json --help" -- "$cur") )
            ;;
        setup)
            COMPREPLY=( $(compgen -W "--hook-host --no-skills --json --help" -- "$cur") )
            ;;
        repro)
            COMPREPLY=( $(compgen -W "--runs --json --help" -- "$cur") )
            ;;
        report)
            COMPREPLY=( $(compgen -W "--since --all --lessons --json --help" -- "$cur") )
            ;;
        watchdog)
            COMPREPLY=( $(compgen -W "--once --dry-run --interval --install-service --uninstall-service --status --json --help" -- "$cur") )
            ;;
        *)
            COMPREPLY=( $(compgen -W "--json --help" -- "$cur") )
            ;;
    esac
}}

complete -F _aaf_completions aaf
"#
    )
}

fn render_zsh() -> String {
    let mut cmd_lines = String::new();
    for (name, desc) in SUBCOMMANDS {
        let _ = writeln!(cmd_lines, "        '{name}:{desc}'");
    }
    format!(
        r#"#compdef aaf
# zsh completion for aaf — evaluate via: eval "$(aaf completions zsh)"

_aaf() {{
    local -a commands
    commands=(
{cmd_lines}    )

    _arguments -C \
        '--json[Print exactly one JSON object on stdout]' \
        '(-h --help)'{{-h,--help}}'[Show help]' \
        '(-V --version)'{{-V,--version}}'[Show version]' \
        '1:command:->cmd' \
        '*::arg:->args'

    case "$state" in
        cmd)
            _describe -t commands 'aaf commands' commands
            ;;
        args)
            case "${{words[1]}}" in
                init)
                    _arguments '--force' '--with-skills' '--hook-host[Hook host]:host:(claude codex gemini antigravity opencode all)' '--host[Skill host]:host:(claude agents all)' '--commit' '--json' '--help'
                    ;;
                gate)
                    _arguments '--scoped' '--full' '--release' '--when-idle' '--idle-wait-secs[Idle wait seconds]:secs:' '--json' '--help'
                    ;;
                slot)
                    _arguments '--label[Slot label]:name:' '--timeout[Admission wait seconds]:secs:' '--exec-timeout[Execution timeout seconds]:secs:' '--json' '--help'
                    ;;
                status)
                    _arguments '--all' '--approval' '--json' '--help'
                    ;;
                board)
                    _values 'board subcommand' add adopt list show ready unblock unfreeze rework cancel done trace import-issues sync-github split dep graph approve-plan undo steer
                    ;;
                accounts)
                    _values 'accounts subcommand' list next cooldown
                    ;;
                proof)
                    _values 'proof subcommand' record verify show
                    ;;
                skills)
                    _values 'skills subcommand' list sync match
                    ;;
                memory)
                    _values 'memory subcommand' add list show prune
                    ;;
                executors)
                    _values 'executors subcommand' list resolve mcp
                    ;;
                ui)
                    _arguments '--port[Port]:port:' '--host[Bind host]:host:' '--key[Bearer token]:token:' '--read-only[Disable mutating actions]' '--qr[Show QR code]' '--open[Open in browser]' '--all[All repos]' '--repo[Repo path]:dir:_files -/' '--json' '--help'
                    ;;
                telegram)
                    _arguments '--once' '--all' '--repo[Repo path]:dir:_files -/' '--send-test' '--json'
                    ;;
                completions)
                    _values 'shell' bash zsh fish
                    ;;
                run)
                    _arguments '--auto' '--once' '--auto-merge' '--land[Landing mode]:mode:(branch pr pr-merge auto)' '--max-parallel[Concurrency]:value:' '--auto-split' '--unsandboxed' '--detach' '--stop' '--accept[Acceptance criterion]:text:' '--priority[Priority]:prio:(P0 P1 P2 P3)' '--scope[Owned path prefix]:path:' '--json' '--help'
                    ;;
                setup)
                    _arguments '--hook-host[Hook hosts]:hosts:' '--no-skills' '--json' '--help'
                    ;;
                repro)
                    _arguments '--runs[Run count]:count:' '--json' '--help'
                    ;;
                report)
                    _arguments '--since[Hours lookback]:hours:' '--all' '--lessons' '--json' '--help'
                    ;;
                watchdog)
                    _arguments '--once' '--dry-run' '--interval[LaunchAgent interval]:secs:' '--install-service' '--uninstall-service' '--status' '--json' '--help'
                    ;;
                *)
                    _arguments '--json' '--help'
                    ;;
            esac
            ;;
    esac
}}

if [ "$funcstack[1]" = "_aaf" ]; then
    _aaf "$@"
else
    compdef _aaf aaf
fi
"#
    )
}

fn render_fish() -> String {
    let mut out = String::from(
        "# fish completion for aaf — evaluate via: aaf completions fish | source\n\
         complete -c aaf -f\n\
         complete -c aaf -l json -d 'Print exactly one JSON object on stdout'\n\
         complete -c aaf -s h -l help -d 'Show help'\n\
         complete -c aaf -s V -l version -d 'Show version'\n",
    );
    for (name, desc) in SUBCOMMANDS {
        let _ = writeln!(
            out,
            "complete -c aaf -n '__fish_use_subcommand' -a '{name}' -d '{desc}'"
        );
    }
    out.push_str(
        r#"complete -c aaf -n '__fish_seen_subcommand_from init' -l force -d 'Overwrite existing config'
complete -c aaf -n '__fish_seen_subcommand_from init' -l with-skills -d 'Sync bundled skills'
complete -c aaf -n '__fish_seen_subcommand_from init' -l hook-host -xa 'claude codex gemini antigravity opencode all' -d 'Hook host adapter'
complete -c aaf -n '__fish_seen_subcommand_from init' -l host -xa 'claude agents all' -d 'Skill host layout'
complete -c aaf -n '__fish_seen_subcommand_from init' -l commit -d 'Commit init files'
complete -c aaf -n '__fish_seen_subcommand_from gate' -l scoped -d 'Run scoped gate'
complete -c aaf -n '__fish_seen_subcommand_from gate' -l full -d 'Run full gate'
complete -c aaf -n '__fish_seen_subcommand_from gate' -l release -d 'Run release gate'
complete -c aaf -n '__fish_seen_subcommand_from gate' -l when-idle -d 'Run only when machine is idle'
complete -c aaf -n '__fish_seen_subcommand_from gate' -l idle-wait-secs -r -d 'Seconds to wait for idle'
complete -c aaf -n '__fish_seen_subcommand_from slot' -l label -r -d 'Measurement label'
complete -c aaf -n '__fish_seen_subcommand_from slot' -l timeout -r -d 'Admission wait timeout seconds'
complete -c aaf -n '__fish_seen_subcommand_from slot' -l exec-timeout -r -d 'Execution timeout seconds'
complete -c aaf -n '__fish_seen_subcommand_from status' -l all -d 'Summarize across all repos'
complete -c aaf -n '__fish_seen_subcommand_from status' -l approval -d 'Inspect head-lock approval state'
complete -c aaf -n '__fish_seen_subcommand_from board' -a 'add adopt list show ready unblock unfreeze rework cancel done trace import-issues sync-github split dep graph approve-plan undo steer'
complete -c aaf -n '__fish_seen_subcommand_from accounts' -a 'list next cooldown'
complete -c aaf -n '__fish_seen_subcommand_from proof' -a 'record verify show'
complete -c aaf -n '__fish_seen_subcommand_from skills' -a 'list sync match'
complete -c aaf -n '__fish_seen_subcommand_from memory' -a 'add list show prune'
complete -c aaf -n '__fish_seen_subcommand_from executors' -a 'list resolve mcp'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l port -r -d 'Listening port'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l host -r -d 'Bind host address'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l key -r -d 'Bearer token'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l read-only -d 'Disable mutating endpoints'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l qr -d 'Print mobile QR pairing code'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l open -d 'Open pairing URL in browser'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l all -d 'Aggregate all repositories'
complete -c aaf -n '__fish_seen_subcommand_from ui' -l repo -r -d 'Repository path'
complete -c aaf -n '__fish_seen_subcommand_from telegram' -l once -d 'Run one poll cycle'
complete -c aaf -n '__fish_seen_subcommand_from completions' -a 'bash zsh fish' -d 'Shell kind'
complete -c aaf -n '__fish_seen_subcommand_from run' -l auto -d 'Keep running Ready tasks'
complete -c aaf -n '__fish_seen_subcommand_from run' -l once -d 'Single-pass mode'
complete -c aaf -n '__fish_seen_subcommand_from run' -l auto-merge -d 'Land clear tasks via merge queue'
complete -c aaf -n '__fish_seen_subcommand_from run' -l land -xa 'branch pr pr-merge auto' -d 'Landing strategy'
complete -c aaf -n '__fish_seen_subcommand_from run' -l max-parallel -r -d 'Concurrent runs or auto'
complete -c aaf -n '__fish_seen_subcommand_from run' -l auto-split -d 'Auto-split Ready root tasks'
complete -c aaf -n '__fish_seen_subcommand_from run' -l unsandboxed -d 'Run without OS sandbox'
complete -c aaf -n '__fish_seen_subcommand_from run' -l detach -d 'Run in background'
complete -c aaf -n '__fish_seen_subcommand_from run' -l stop -d 'Drain and stop running factory'
complete -c aaf -n '__fish_seen_subcommand_from run' -l accept -r -d 'Inline GOAL acceptance criterion'
complete -c aaf -n '__fish_seen_subcommand_from run' -l priority -xa 'P0 P1 P2 P3' -d 'Inline GOAL priority'
complete -c aaf -n '__fish_seen_subcommand_from run' -l scope -r -d 'Inline GOAL scope prefix'
complete -c aaf -n '__fish_seen_subcommand_from setup' -l hook-host -r -d 'Hook hosts to register'
complete -c aaf -n '__fish_seen_subcommand_from setup' -l no-skills -d 'Skip bundled skills sync'
complete -c aaf -n '__fish_seen_subcommand_from repro' -l runs -r -d 'Confirmation run count'
complete -c aaf -n '__fish_seen_subcommand_from report' -l since -r -d 'Hours lookback'
complete -c aaf -n '__fish_seen_subcommand_from report' -l all -d 'Aggregate all repositories'
complete -c aaf -n '__fish_seen_subcommand_from report' -l lessons -d 'Suggest memory rules'
complete -c aaf -n '__fish_seen_subcommand_from watchdog' -l once -d 'Run one check pass'
complete -c aaf -n '__fish_seen_subcommand_from watchdog' -l dry-run -d 'Report without mutating'
complete -c aaf -n '__fish_seen_subcommand_from watchdog' -l interval -r -d 'LaunchAgent interval seconds'
complete -c aaf -n '__fish_seen_subcommand_from watchdog' -l install-service -d 'Install LaunchAgent'
complete -c aaf -n '__fish_seen_subcommand_from watchdog' -l uninstall-service -d 'Uninstall LaunchAgent'
complete -c aaf -n '__fish_seen_subcommand_from watchdog' -l status -d 'Show LaunchAgent status'
"#,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_shells_sync_cli_flags_and_drop_stale_entries() {
        for shell in [ShellKind::Bash, ShellKind::Zsh, ShellKind::Fish] {
            let s = render_script(shell);
            assert!(!s.contains("--bind"), "{shell:?} still contains --bind");
            assert!(!s.contains("--token"), "{shell:?} still contains --token");
            assert!(
                !s.contains("list check"),
                "{shell:?} still has stale executors check"
            );
            assert!(
                !s.contains("'list', 'check'"),
                "{shell:?} still has stale executors check"
            );

            for expected in [
                "when-idle",
                "idle-wait-secs",
                "exec-timeout",
                "approval",
                "read-only",
                "resolve",
                "mcp",
                "memory",
                "prune",
                "match",
                "notify",
                "repro",
                "report",
                "setup",
                "watchdog",
            ] {
                assert!(s.contains(expected), "{shell:?} missing {expected}");
            }
        }
    }

    #[test]
    fn completions_subcommands_match_clap_cli_exactly() {
        use clap::CommandFactory;
        use std::collections::BTreeSet;

        let clap_cmds: BTreeSet<String> = crate::Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        let comp_cmds: BTreeSet<String> =
            SUBCOMMANDS.iter().map(|(n, _)| (*n).to_string()).collect();
        assert_eq!(
            comp_cmds.len(),
            SUBCOMMANDS.len(),
            "duplicate in SUBCOMMANDS"
        );
        assert_eq!(comp_cmds, clap_cmds);
    }

    #[test]
    fn all_shells_include_every_board_subcommand_from_clap() {
        use clap::CommandFactory;

        let root = crate::Cli::command();
        let board = root
            .get_subcommands()
            .find(|c| c.get_name() == "board")
            .expect("board subcommand");
        let board_subs: Vec<&str> = board.get_subcommands().map(|c| c.get_name()).collect();
        assert!(!board_subs.is_empty());
        for shell in [ShellKind::Bash, ShellKind::Zsh, ShellKind::Fish] {
            let script = render_script(shell);
            for sub in &board_subs {
                assert!(
                    script.contains(sub),
                    "{shell:?} completions missing `board {sub}`"
                );
            }
        }
    }
}
