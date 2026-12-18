//! `dit`: a git-shaped command line over a DAW project folder's saves and commits.
//!
//! The command line is a library so an embedding app can run it in its own process: [`run`] takes
//! the environment, the stderr stream and the source of signed-in connections as a [`Context`],
//! and nothing in a command reaches for the process's own. The terminal's `dit` is
//! [`main_process`]: external subcommands (`dit <foo>`) dispatch git-style to `dit-<foo>` next to
//! the running binary or on `PATH`; built-in commands hand off to a running daemon over the local
//! socket or run locally when none answers.

mod active_set;
pub mod backfill;
mod branch;
pub mod commands;
mod config;
mod context;
pub mod external;
mod login;
mod merge;
pub mod output;
pub mod push;
mod remote;
mod restore;
mod script;
mod sync;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;

pub use commands::CliError;
pub use context::{
    Context, Env, IsOpenFn, OpenInDawFn, OpenSetPathFn, RemoteSource, SystemRemote, home_dir,
};

#[derive(Parser)]
#[command(
    name = "dit",
    version,
    about = "Saves and commits for a DAW project folder"
)]
pub struct Cli {
    /// Print the result as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Make the current project folder a repo and record a save of every set.
    Init,
    /// Record a save of each set that changed and report what is waiting to be committed.
    Status {
        /// A set file name, with or without its extension.
        set: Option<String>,
    },
    /// List a set's commits, newest first, with the saves folded under each.
    Log {
        /// A set file name, with or without its extension.
        set: Option<String>,
        /// Show history for this branch.
        #[arg(short, long, value_name = "NAME")]
        branch: Option<String>,
    },
    /// Commit a set's latest save.
    Commit {
        /// The commit message; the summary of what changed when left out.
        #[arg(short, long, conflicts_with = "ai")]
        message: Option<String>,
        /// Generate the commit message from the diff with your configured LLM.
        #[arg(long, conflicts_with = "message")]
        ai: bool,
        /// Keep the commit here: do not push it to the remote afterwards.
        #[arg(long)]
        no_push: bool,
        /// Record this set as a rename of an existing tracked set file, preserving lineage.
        #[arg(long = "rename-of", value_name = "FILE")]
        rename_of: Option<String>,
        /// A set file name, with or without its extension.
        set: Option<String>,
    },
    /// List, create, rename or delete branches of a set.
    Branch {
        /// Create a new branch with this name (lists branches when omitted).
        #[arg(conflicts_with_all = ["delete", "rename"])]
        name: Option<String>,
        /// Delete the named branch (refuses `main` and open files).
        #[arg(
            short = 'd',
            long = "delete",
            value_name = "NAME",
            conflicts_with_all = ["name", "rename", "from"]
        )]
        delete: Option<String>,
        /// Rename a branch: `-m <old> <new>`.
        #[arg(
            short = 'm',
            long = "rename",
            num_args = 2,
            value_names = ["OLD", "NEW"],
            conflicts_with_all = ["name", "delete", "from"]
        )]
        rename: Option<Vec<String>>,
        /// Target set file name, with or without its extension.
        #[arg(long, value_name = "SET")]
        set: Option<String>,
        /// Create the new branch from this commit id prefix instead of `main`'s head.
        #[arg(long, value_name = "COMMIT", conflicts_with_all = ["delete", "rename"])]
        from: Option<String>,
        /// Keep the branch's set file on disk when deleting the branch.
        #[arg(long, requires = "delete")]
        keep_file: bool,
    },
    /// Merge another branch into the target branch of a set.
    Merge {
        /// Branch to merge into the target branch.
        #[arg(
            required_unless_present_any = ["continue_op", "abort"],
            conflicts_with_all = ["continue_op", "abort"]
        )]
        branch: Option<String>,
        /// Target set or branch working file, with or without its extension.
        #[arg(long, value_name = "SET", conflicts_with_all = ["continue_op", "abort"])]
        set: Option<String>,
        /// Resolve a conflict key: `--pick <key>=ours` or `--pick <key>=theirs`. Repeat for multiple conflicts.
        #[arg(long = "pick", value_name = "KEY=SIDE", conflicts_with = "abort")]
        picks: Vec<String>,
        /// Continue a merge paused on conflicts after picking resolutions.
        #[arg(long = "continue", conflicts_with_all = ["branch", "set", "abort"])]
        continue_op: bool,
        /// Abort an in-progress merge without touching the working file or branch ref.
        #[arg(long, conflicts_with_all = ["branch", "set", "picks", "continue_op"])]
        abort: bool,
    },
    /// Replay commits from a branch onto another branch.
    Rebase {
        /// Base branch to replay commits onto.
        #[arg(
            required_unless_present_any = ["continue_op", "abort"],
            conflicts_with_all = ["continue_op", "abort"]
        )]
        branch: Option<String>,
        /// Target branch working file to rebase, with or without its extension.
        #[arg(long, value_name = "SET", conflicts_with_all = ["continue_op", "abort"])]
        set: Option<String>,
        /// Resolve a conflict key: `--pick <key>=ours` or `--pick <key>=theirs`. Repeat for multiple conflicts.
        #[arg(long = "pick", value_name = "KEY=SIDE", conflicts_with = "abort")]
        picks: Vec<String>,
        /// Continue a rebase paused on conflicts after picking resolutions.
        #[arg(long = "continue", conflicts_with_all = ["branch", "set", "abort"])]
        continue_op: bool,
        /// Abort an in-progress rebase and restore the original branch head and working file.
        #[arg(long, conflicts_with_all = ["branch", "set", "picks", "continue_op"])]
        abort: bool,
    },
    /// Clone a repo from a remote URL, hub repo id, or bare folder path into a new local project folder.
    Clone {
        /// Remote URL (e.g. https://<host>/repos/<id>), numeric repo id, or path to a folder remote.
        url: String,
        /// Destination folder; `<Repo Name> Project` inside the current directory when omitted.
        dir: Option<PathBuf>,
    },
    /// Fetch remote branch refs and missing objects from the remote without modifying working files.
    Fetch {
        /// A set file name, with or without its extension; every set when left out.
        set: Option<String>,
    },
    /// Fetch updates from the remote and apply them safely without overwriting local work.
    Pull {
        /// A set file name, with or without its extension; every set when left out.
        set: Option<String>,
        /// Pull only this branch; every branch when left out.
        #[arg(short, long, value_name = "NAME")]
        branch: Option<String>,
    },
    /// Send a set's saves and commits to the bound remote; every set when none is named.
    Push {
        /// A set file name, with or without its extension.
        set: Option<String>,
    },
    /// Show or update the remote this repo pushes to.
    Remote {
        /// Show the bound remote URL/path and hub repo id.
        #[arg(short = 'v', long = "verbose")]
        verbose: bool,
        #[command(subcommand)]
        command: Option<RemoteCommand>,
    },
    /// This repo's settings on its remote.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Show what changed between two saves or commits.
    Diff {
        /// A commit or save id prefix (at least 4 hex characters): the older side. With no ids, the
        /// branch head is compared to the latest save.
        a: Option<String>,
        /// A commit or save id prefix: the newer side. With only `a`, the latest save of the file
        /// `a` was recorded from.
        b: Option<String>,
        /// A set file name, with or without its extension. Ignored when ids are given.
        #[arg(long)]
        set: Option<String>,
    },
    /// Record a save of a set now.
    Save {
        /// A set file name, with or without its extension.
        set: Option<String>,
    },
    /// Open an existing branch in the DAW, or with `-b <name>` write a commit out as a new branch.
    Checkout {
        /// An existing branch name to open in the DAW, or a commit id prefix when `-b` is given.
        target: String,
        /// Create a new branch with this name from the given commit id prefix.
        #[arg(short = 'b', value_name = "NAME")]
        branch: Option<String>,
        /// Target set file name when opening an existing branch.
        #[arg(long, value_name = "SET", conflicts_with = "branch")]
        set: Option<String>,
        /// Print the branch file path without launching the DAW.
        #[arg(long, conflicts_with = "branch")]
        no_open: bool,
    },
    /// Bring a commit a remote holds, such as one made on another computer, in as a new branch of the repo
    /// that tracks it.
    Restore {
        /// The commit's numeric id on an HTTP remote, or a hex commit hash prefix on a folder remote.
        #[arg(value_parser = parse_restore_commit_arg)]
        commit: String,
        /// The new branch's name; `restore-` and the commit's first hex digits when left out.
        #[arg(long, value_name = "BRANCH")]
        name: Option<String>,
    },
    /// Show how long each set was open: in all, since its last commit, and in each commit.
    Time {
        /// A set file name, with or without its extension.
        set: Option<String>,
    },
    /// The control-surface script that tells dit which set the DAW has open.
    Script {
        #[command(subcommand)]
        command: ScriptCommand,
    },
    /// Sign this machine in to a remote: approve it once in the browser, and the session token goes to the
    /// system keyring.
    Login {
        /// The remote's address, such as https://hub.example.com. The last remote signed in to when left out.
        url: Option<String>,
    },
    /// End this machine's session on its remote and remove the token.
    Logout,
    /// Show who this machine is signed in as.
    Whoami,
    /// Report the currently open DAW set and its `.dit` repository metadata.
    ActiveSet {
        /// Optional audio sample file paths from the open set, used as fallback hints.
        #[arg(long = "sample", value_name = "PATH")]
        samples: Vec<PathBuf>,
    },
    /// Discover DAW project folders on this machine.
    Backfill {
        /// The folders to search for projects, instead of the DAW's own and Music. Repeat it to search several.
        #[arg(long = "in", value_name = "ROOT")]
        roots: Vec<PathBuf>,
    },
    /// External subcommand (`dit <foo> [args...]` -> `dit-<foo>` next to `dit` or on `PATH`).
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
pub enum ScriptCommand {
    /// Put the script where the DAW looks for it (the User Library's Remote Scripts), or bring it up to date.
    Install,
    /// Say whether it is installed, current and switched on in the DAW.
    Status,
}

#[derive(Subcommand)]
pub enum RemoteCommand {
    /// Initialize (if needed) and bind a bare folder remote at `<path>`.
    Add {
        /// Filesystem path to the folder remote (local drive, NAS, or synced folder).
        path: PathBuf,
    },
    /// Point this repo at the address its remote moved to, keeping the hub repo it pushes to. Run dit login with
    /// that address first.
    Set {
        /// The remote's new address, such as https://hub.example.com.
        url: String,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Whether this repo's sample objects are pushed with its commits. Alone, prints the setting as last heard from
    /// the remote.
    PushSamples {
        /// Set it on the remote: on or off.
        value: Option<Toggle>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Toggle {
    On,
    Off,
}

/// What a command printed, and the line for stderr that fails it after that output: the part of a push that went
/// through is shown, then the hub's refusal ends it with a non-zero exit.
#[derive(Debug)]
pub struct Done {
    pub text: String,
    pub refusal: Option<String>,
}

/// Runs `cli` in the folder `cwd`.
pub fn run(cli: Cli, cwd: &Path, cx: &mut Context) -> Result<Done, CliError> {
    let mut refusal = None;
    let text = match cli.command {
        Command::Init => render(cli.json, &commands::init(cx, cwd)?, output::init),
        Command::Status { set } => render(
            cli.json,
            &commands::status(cx, cwd, set.as_deref())?,
            output::status,
        ),
        Command::Log { set, branch } => render(
            cli.json,
            &commands::log(cx, cwd, set.as_deref(), branch.as_deref())?,
            output::log,
        ),
        Command::Commit {
            message,
            ai,
            no_push,
            rename_of,
            set,
        } => {
            let result = commands::commit(
                cx,
                cwd,
                commands::CommitOptions {
                    message: message.as_deref(),
                    ai,
                    set: set.as_deref(),
                    no_push,
                    rename_of: rename_of.as_deref(),
                },
            )?;
            render(cli.json, &result, output::commit)
        }
        Command::Branch {
            name,
            delete,
            rename,
            set,
            from,
            keep_file,
        } => {
            if let Some(target_name) = delete {
                render(
                    cli.json,
                    &branch::delete(cx, cwd, &target_name, set.as_deref(), keep_file)?,
                    output::branch_deleted,
                )
            } else if let Some(pair) = rename {
                let old = pair
                    .first()
                    .ok_or_else(|| CliError("Missing old branch name.".to_string()))?;
                let new = pair
                    .get(1)
                    .ok_or_else(|| CliError("Missing new branch name.".to_string()))?;
                render(
                    cli.json,
                    &branch::rename(cx, cwd, old, new, set.as_deref())?,
                    output::branch_renamed,
                )
            } else if let Some(new_name) = name {
                render(
                    cli.json,
                    &branch::create(cx, cwd, &new_name, set.as_deref(), from.as_deref())?,
                    output::branch_created,
                )
            } else {
                render(
                    cli.json,
                    &branch::list(cx, cwd, set.as_deref())?,
                    output::branch_list,
                )
            }
        }
        Command::Merge {
            branch,
            set,
            picks,
            continue_op,
            abort,
        } => {
            let result = if abort {
                merge::merge_abort(cx, cwd)?
            } else if continue_op {
                merge::merge_continue(cx, cwd, &picks)?
            } else {
                let source = branch
                    .as_deref()
                    .ok_or_else(|| CliError("Missing branch to merge.".to_string()))?;
                merge::merge(cx, cwd, source, set.as_deref(), &picks)?
            };
            refusal = output::merge_refusal(&result);
            render(cli.json, &result, output::merge)
        }
        Command::Rebase {
            branch,
            set,
            picks,
            continue_op,
            abort,
        } => {
            let result = if abort {
                merge::rebase_abort(cx, cwd)?
            } else if continue_op {
                merge::rebase_continue(cx, cwd, &picks)?
            } else {
                let onto = branch
                    .as_deref()
                    .ok_or_else(|| CliError("Missing branch to rebase onto.".to_string()))?;
                merge::rebase(cx, cwd, onto, set.as_deref(), &picks)?
            };
            refusal = output::rebase_refusal(&result);
            render(cli.json, &result, output::rebase)
        }
        Command::Clone { url, dir } => render(
            cli.json,
            &sync::clone(cx, cwd, &url, dir.as_deref())?,
            output::clone,
        ),
        Command::Fetch { set } => render(
            cli.json,
            &sync::fetch(cx, cwd, set.as_deref())?,
            output::fetch,
        ),
        Command::Pull { set, branch } => render(
            cli.json,
            &sync::pull(cx, cwd, set.as_deref(), branch.as_deref())?,
            output::pull,
        ),
        Command::Push { set } => {
            let result = push::push(cx, cwd, set.as_deref())?;
            refusal = result.refused.as_deref().map(output::push_refusal);
            render(cli.json, &result, output::push)
        }
        Command::Remote { verbose, command } => match command {
            None => render(
                cli.json,
                &remote::show(cx, cwd, verbose)?,
                output::remote_show,
            ),
            Some(RemoteCommand::Add { path }) => {
                render(cli.json, &remote::add(cx, cwd, &path)?, output::remote_add)
            }
            Some(RemoteCommand::Set { url }) => {
                render(cli.json, &remote::set(cx, cwd, &url)?, output::remote_set)
            }
        },
        Command::Config {
            command: ConfigCommand::PushSamples { value },
        } => render(
            cli.json,
            &config::push_samples(cx, cwd, value.map(|toggle| matches!(toggle, Toggle::On)))?,
            output::push_samples,
        ),
        Command::Diff { a, b, set } => render(
            cli.json,
            &commands::diff(cx, cwd, a.as_deref(), b.as_deref(), set.as_deref())?,
            output::diff,
        ),
        Command::Save { set } => render(
            cli.json,
            &commands::save(cx, cwd, set.as_deref())?,
            output::save,
        ),
        Command::Checkout {
            target,
            branch,
            set,
            no_open,
        } => match branch {
            Some(new_branch) => render(
                cli.json,
                &commands::checkout(cx, cwd, &target, &new_branch)?,
                output::checkout,
            ),
            None => render(
                cli.json,
                &commands::checkout_branch(cx, cwd, &target, set.as_deref(), no_open)?,
                output::checkout,
            ),
        },
        Command::Restore { commit, name } => render(
            cli.json,
            &restore::restore(cx, cwd, &commit, name.as_deref())?,
            output::restore,
        ),
        Command::Script { command } => render(
            cli.json,
            &script::script(matches!(command, ScriptCommand::Install))?,
            output::script,
        ),
        Command::Time { set } => render(
            cli.json,
            &commands::time(cx, cwd, set.as_deref())?,
            output::time,
        ),
        Command::Login { url } => render(
            cli.json,
            &login::login(cx, url.as_deref())?,
            output::signed_in,
        ),
        Command::Logout => render(cli.json, &login::logout(cx)?, output::logout),
        Command::Whoami => render(cli.json, &login::whoami(cx)?, output::signed_in),
        Command::ActiveSet { samples } => render(
            cli.json,
            &active_set::resolve(cx, &samples)?,
            output::active_set,
        ),
        Command::Backfill { roots } => render(
            cli.json,
            &backfill::list(cx, cwd, &roots)?,
            output::backfill_list,
        ),
        Command::External(args) => {
            let subcmd = args
                .first()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(CliError(format!(
                "dit: '{subcmd}' is not a dit command. See 'dit --help'."
            )));
        }
    };
    Ok(Done { text, refusal })
}

fn render<T: Serialize>(json: bool, result: &T, human: fn(&T) -> String) -> String {
    if json {
        output::json(result)
    } else {
        human(result)
    }
}

/// How a command ended, as the terminal shows it and as the socket carries it: its text and a newline on stdout,
/// then its refusal or error on stderr, with a failing exit code for either. A refused push with nothing sent
/// before it has nothing to show above the refusal.
pub fn finish(result: Result<Done, CliError>) -> dit_ipc::Done {
    match result {
        Ok(Done {
            text,
            refusal: None,
        }) => dit_ipc::Done {
            stdout: format!("{text}\n"),
            code: 0,
            refusal: None,
        },
        Ok(Done {
            text,
            refusal: Some(refusal),
        }) => dit_ipc::Done {
            stdout: if text.is_empty() {
                text
            } else {
                format!("{text}\n")
            },
            code: 1,
            refusal: Some(refusal),
        },
        Err(error) => dit_ipc::Done {
            stdout: String::new(),
            code: 1,
            refusal: Some(error.to_string()),
        },
    }
}

/// Runs the command line a client sent, as an embedding app does for the cli: the same text, JSON
/// and exit code a local run gives, with `run`'s environment and the app's own `remote`. What the
/// command writes to stderr goes to `err`.
pub fn handle(run: dit_ipc::Run, err: &mut dyn Write, remote: &dyn RemoteSource) -> dit_ipc::Done {
    handle_with_open_set(run, err, remote, None)
}

/// Like [`handle`], additionally providing the running app's live open-set path for `dit active-set`.
pub fn handle_with_open_set(
    run: dit_ipc::Run,
    err: &mut dyn Write,
    remote: &dyn RemoteSource,
    open_set_path: Option<&OpenSetPathFn<'_>>,
) -> dit_ipc::Done {
    let argv = std::iter::once("dit".to_string()).chain(run.argv);
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        // Help and version are answers, not failures.
        Err(error) if !error.use_stderr() => {
            return dit_ipc::Done {
                stdout: error.to_string(),
                code: 0,
                refusal: None,
            };
        }
        Err(error) => {
            return dit_ipc::Done {
                stdout: String::new(),
                code: error.exit_code(),
                refusal: Some(error.to_string().trim_end().to_string()),
            };
        }
    };
    let mut cx = Context::new(run.env, err, remote);
    cx.open_set_path = open_set_path;
    finish(self::run(cli, &run.cwd, &mut cx))
}

/// The terminal's `dit`: parses the process's arguments; dispatches external subcommands git-style
/// to `dit-<cmd>` next to `dit` or on `PATH`; for built-in commands, hands off to a running app
/// over the local socket or runs locally when none answers.
pub fn main_process() -> ExitCode {
    let cli = Cli::parse();
    if let Command::External(args) = cli.command {
        return external::exec(&args, cli.json);
    }
    let done = match std::env::current_dir() {
        Ok(cwd) => match served(&cwd) {
            Ok(Some(done)) => done,
            Ok(None) => locally(cli, &cwd),
            Err(error) => finish(Err(error)),
        },
        Err(error) => finish(Err(CliError(format!("current folder: {error}")))),
    };
    // A stdout that is closed (`dit log | head`) is the reader's choice, not a failure of the command.
    let _ = io::stdout().write_all(done.stdout.as_bytes());
    if let Some(refusal) = done.refusal {
        eprintln!("{refusal}");
    }
    ExitCode::from(u8::try_from(done.code).unwrap_or(1))
}

fn locally(cli: Cli, cwd: &Path) -> dit_ipc::Done {
    let mut stderr = io::stderr();
    let mut cx = Context::new(Env::from_process(), &mut stderr, &SystemRemote);
    finish(run(cli, cwd, &mut cx))
}

/// The app's answer to this process's command line; `None` when no app is running.
#[cfg(any(unix, windows))]
fn served(cwd: &Path) -> Result<Option<dit_ipc::Done>, CliError> {
    let Some(path) = dit_ipc::default_path() else {
        return Ok(None);
    };
    let Some(mut client) = dit_ipc::Client::connect(&path).map_err(|e| CliError(e.to_string()))?
    else {
        return Ok(None);
    };
    let argv = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            CliError("Arguments must be valid UTF-8 while the dit app runs.".to_string())
        })?;
    let run = dit_ipc::Run {
        cwd: cwd.to_path_buf(),
        env: Env::from_process(),
        argv,
    };
    client
        .run(run, &mut io::stderr())
        .map(Some)
        .map_err(|e| CliError(e.to_string()))
}

fn parse_restore_commit_arg(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.parse::<i64>().is_ok() {
        return Ok(trimmed.to_string());
    }
    if (4..=64).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(trimmed.to_ascii_lowercase());
    }
    Err(format!(
        "`{raw}` is neither a numeric commit id nor a hex commit hash prefix (4 to 64 hex chars)"
    ))
}

#[cfg(not(any(unix, windows)))]
fn served(_cwd: &Path) -> Result<Option<dit_ipc::Done>, CliError> {
    Ok(None)
}
