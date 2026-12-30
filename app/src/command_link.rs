//! The `souffle` command: a link to the program of this app, that the user
//! installs, replaces and uninstalls in Settings (SOU-445).
//!
//! `/usr/local/bin` belongs to root on most Macs. `FOLDERS` then `CHANGE` are
//! all that ever runs with the rights of an administrator. They check the disk
//! once more, so nothing the app saw earlier is trusted.

use std::ffi::{CString, OsStr};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use objc2_foundation::{
    NSData, NSDictionary, NSPropertyListMutabilityOptions, NSPropertyListSerialization, NSString,
};

use crate::constants::{APP_IDENTIFIER, NIGHTLY_APP_IDENTIFIER};
use crate::permissions::{app_bundle_path_from_exe, same_file};

/// In the PATH of every terminal, from `/etc/paths`.
const COMMAND_PATH: &str = "/usr/local/bin/souffle";

/// What is at the path of the command, as the disk says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandState {
    Absent,
    /// A link to this app.
    Installed(SouffleLink),
    /// A link to another copy of Soufflé, Nightly included.
    OtherCopy(SouffleLink),
    /// A link to a copy of Soufflé that is gone, as its text says.
    Gone(SouffleLink),
    /// A link to anything else that is gone.
    Broken(PathBuf),
    /// A file, a folder, or a link to anything else.
    Taken,
    Unreadable(String),
}

/// A link that leads to a copy of Soufflé, or did. Only [`CommandState::read`]
/// builds one, and only such a link can be replaced or removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SouffleLink {
    /// What the link holds.
    text: PathBuf,
    app: PathBuf,
}

impl SouffleLink {
    /// The bundle it leads to.
    pub fn app(&self) -> &Path {
        &self.app
    }
}

impl CommandState {
    fn read(link: &Path, program: &Path) -> io::Result<Self> {
        match link.symlink_metadata() {
            Ok(found) if found.is_symlink() => {}
            Ok(_) => return Ok(Self::Taken),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::Absent),
            Err(error) => return Err(error),
        }
        let text = link.read_link()?;
        // The proof is about this text, which the change compares again.
        let folder = link.parent().unwrap_or(Path::new("/"));
        let target = match folder.join(&text).canonicalize() {
            Ok(target) => target,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Self::dead(text, program));
            }
            Err(error) => return Err(error),
        };
        let Some(app) = souffle_app(&target)? else {
            return Ok(Self::Taken);
        };
        let found = SouffleLink { text, app };
        Ok(if same_file(&target, program) {
            Self::Installed(found)
        } else {
            Self::OtherCopy(found)
        })
    }

    /// People move and delete apps, and each Nightly has a name of its own. No
    /// bundle is left to identify, so the text has to be the path of a program
    /// like ours.
    fn dead(text: PathBuf, program: &Path) -> Self {
        match app_bundle_path_from_exe(&text) {
            Some(app) if text.is_absolute() && text.file_name() == program.file_name() => {
                let app = app.to_path_buf();
                Self::Gone(SouffleLink { text, app })
            }
            _ => Self::Broken(text),
        }
    }
}

/// The bundle `program` is the main program of, if it is a Soufflé. Its
/// identifier says so: a name proves nothing.
fn souffle_app(program: &Path) -> io::Result<Option<PathBuf>> {
    let Some(app) = app_bundle_path_from_exe(program) else {
        return Ok(None);
    };
    let info = match std::fs::read(app.join("Contents/Info.plist")) {
        Ok(info) => info,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let [identifier, main] = texts_of(&info, ["CFBundleIdentifier", "CFBundleExecutable"]);
    let is_souffle = identifier.is_some_and(|identifier| {
        [APP_IDENTIFIER, NIGHTLY_APP_IDENTIFIER].contains(&identifier.as_str())
    }) && main.is_some_and(|main| program.file_name() == Some(OsStr::new(&main)));
    Ok(is_souffle.then(|| app.to_path_buf()))
}

fn texts_of<const N: usize>(plist: &[u8], keys: [&str; N]) -> [Option<String>; N] {
    // SAFETY: the format is optional, so its pointer may be null.
    let plist = unsafe {
        NSPropertyListSerialization::propertyListWithData_options_format_error(
            &NSData::with_bytes(plist),
            NSPropertyListMutabilityOptions::Immutable,
            std::ptr::null_mut(),
        )
    };
    let info = plist
        .ok()
        .and_then(|plist| plist.downcast::<NSDictionary>().ok());
    keys.map(|key| {
        let value = info.as_ref()?.objectForKey(&NSString::from_str(key))?;
        Some(value.downcast::<NSString>().ok()?.to_string())
    })
}

/// Whether a link to `program` lasts. An app opened from its disk image, or
/// that macOS runs from a temporary copy, is on a read-only volume.
fn lasts(program: &Path) -> bool {
    app_bundle_path_from_exe(program).is_some()
        && !program
            .components()
            .any(|part| part.as_os_str() == "AppTranslocation")
        && is_on_a_writable_volume(program)
}

fn is_on_a_writable_volume(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut volume = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `statfs` fills `volume` when it returns 0.
    unsafe {
        libc::statfs(path.as_ptr(), volume.as_mut_ptr()) == 0
            && volume.assume_init().f_flags & libc::MNT_RDONLY as u32 == 0
    }
}

/// What the user can ask for. Each state allows one at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAction {
    Install,
    Replace,
    Uninstall,
}

/// How a change that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeEnd {
    Done,
    /// The user closed the window of macOS.
    Cancelled,
    /// The path no longer held what the change was for, or the new target was
    /// no longer a program: nothing was done.
    Outdated,
    /// The folder is not one where the rights of an administrator are used:
    /// nothing was done.
    FolderRefused,
}

type AsAdministrator = dyn Fn(&Change<'_>) -> Result<ChangeEnd, String> + Send + Sync;

pub struct CommandLink {
    path: PathBuf,
    /// The program of this app, by the path it was started by: an update
    /// leaves it the same.
    program: PathBuf,
    as_administrator: Box<AsAdministrator>,
}

impl CommandLink {
    /// The real one. Tests make theirs with [`Self::new`], in a folder of
    /// their own.
    pub fn of_this_app() -> Self {
        Self::new(
            COMMAND_PATH.into(),
            std::env::current_exe().unwrap_or_default(),
            |change| change.run_as_administrator(),
        )
    }

    /// `as_administrator` runs a change where this app may not write:
    /// [`Change::run_as_administrator`], or a fake.
    pub fn new(
        path: PathBuf,
        program: PathBuf,
        as_administrator: impl Fn(&Change<'_>) -> Result<ChangeEnd, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            path,
            program,
            as_administrator: Box::new(as_administrator),
        }
    }

    pub fn state(&self) -> CommandState {
        CommandState::read(&self.path, &self.program)
            .unwrap_or_else(|error| CommandState::Unreadable(error.to_string()))
    }

    /// Whether a link can lead to this copy of the app.
    pub fn can_link(&self) -> bool {
        lasts(&self.program)
    }

    /// Waits for the user when macOS asks for a password.
    pub fn apply(&self, action: CommandAction) -> Result<ChangeEnd, String> {
        let state = self.state();
        match self.change(&state) {
            Some((allowed, change)) if allowed == action => {
                if may_write_beside(&self.path) {
                    change.run()
                } else {
                    (self.as_administrator)(&change)
                }
            }
            Some(_) | None => Ok(ChangeEnd::Outdated),
        }
    }

    fn change<'a>(&'a self, state: &'a CommandState) -> Option<(CommandAction, Change<'a>)> {
        let (action, seen) = match state {
            CommandState::Absent => (CommandAction::Install, None),
            CommandState::OtherCopy(link) | CommandState::Gone(link) => {
                (CommandAction::Replace, Some(link))
            }
            CommandState::Installed(link) => (CommandAction::Uninstall, Some(link)),
            CommandState::Broken(_) | CommandState::Taken | CommandState::Unreadable(_) => {
                return None;
            }
        };
        let wanted = match action {
            CommandAction::Install | CommandAction::Replace => {
                Some(self.can_link().then_some(self.program.as_path())?)
            }
            CommandAction::Uninstall => None,
        };
        let link = &self.path;
        Some((action, Change { link, seen, wanted }))
    }
}

/// Whether this process can change the folder of `link`, or create it.
fn may_write_beside(link: &Path) -> bool {
    link.ancestors()
        .skip(1)
        .find(|folder| folder.exists())
        .and_then(|folder| CString::new(folder.as_os_str().as_bytes()).ok())
        // SAFETY: `access` only reads the path.
        .is_some_and(|folder| unsafe {
            libc::access(folder.as_ptr(), libc::W_OK | libc::X_OK) == 0
        })
}

/// `$1` is the link, `$2` what it holds now (empty when nothing may be there),
/// `$3` what it must hold (empty to remove it).
const CHANGE: &str = r#"umask 022
if [ -n "$3" ]; then
    [ -f "$3" ] && [ -x "$3" ] || exit 64
fi
if [ -n "$2" ]; then
    [ -L "$1" ] && [ "$(/usr/bin/readlink "$1")" = "$2" ] || exit 64
    /bin/rm "$1" || exit
elif [ -e "$1" ] || [ -L "$1" ]; then
    exit 64
fi
[ -n "$3" ] || exit 0
/bin/mkdir -p "${1%/*}" && /bin/ln -sh "$3" "$1""#;

/// Goes before `CHANGE` when it runs as root. `/usr/local` and its `bin` must
/// be folders of root itself: a link, or a folder of someone else, would take
/// the change to a place that the user did not agree to.
const FOLDERS: &str = r#"for folder in "${1%/*/*}" "${1%/*}"; do
    if [ -L "$folder" ] || [ -e "$folder" ]; then
        [ ! -L "$folder" ] && [ -d "$folder" ] && [ -O "$folder" ] || exit 65
    fi
done
"#;

/// The exit code of `CHANGE` when the disk is not as expected.
const OUTDATED: i32 = 64;

/// The exit code of `FOLDERS`.
const FOLDER_REFUSED: i32 = 65;

/// The error of AppleScript for a window the user closed.
const USER_CANCELLED: i32 = -128;

/// Every value comes as an argument and goes to the shell quoted. Answers with
/// the exit code or the error number, then the message on the next lines.
const ASK: &str = r#"on run {theLink, seen, wanted, change, reason}
    set command to "set -- " & quoted form of theLink & " " & quoted form of seen & " " & quoted form of wanted & linefeed & change
    try
        do shell script command with prompt reason with administrator privileges
        return "0"
    on error message number code
        return (code as text) & linefeed & message
    end try
end run"#;

/// One change of one link, that [`CommandLink::apply`] allows.
#[derive(Debug)]
pub struct Change<'a> {
    link: &'a Path,
    seen: Option<&'a SouffleLink>,
    wanted: Option<&'a Path>,
}

impl Change<'_> {
    fn arguments(&self) -> [&OsStr; 3] {
        let seen = self.seen.map(|link| link.text.as_os_str());
        let wanted = self.wanted.map(Path::as_os_str);
        [
            self.link.as_os_str(),
            seen.unwrap_or_default(),
            wanted.unwrap_or_default(),
        ]
    }

    /// With the rights of this process.
    pub fn run(&self) -> Result<ChangeEnd, String> {
        self.run_in_shell(CHANGE)
    }

    fn run_in_shell(&self, script: &str) -> Result<ChangeEnd, String> {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", script, "sh"]).args(self.arguments());
        let ended = output_of(shell)?;
        match ended.status.code() {
            Some(code) => end_of(code, &String::from_utf8_lossy(&ended.stderr)),
            None => Err(ended.status.to_string()),
        }
    }

    /// With the password of an administrator, which macOS asks for in a window
    /// of its own. This app never sees it.
    pub fn run_as_administrator(&self) -> Result<ChangeEnd, String> {
        self.run_script(ASK)
    }

    fn run_script(&self, script: &str) -> Result<ChangeEnd, String> {
        let reason = crate::i18n::current()
            .strings()
            .messages
            .command_change_prompt;
        let mut ask = Command::new("/usr/bin/osascript");
        ask.args(["-e", script])
            .args(self.arguments())
            .args([as_root().as_str(), reason]);
        let ended = output_of(ask)?;
        let answer = String::from_utf8_lossy(&ended.stdout);
        let (code, message) = answer.split_once('\n').unwrap_or((&answer, ""));
        match code.parse() {
            Ok(code) => end_of(code, message),
            Err(_) => Err(String::from_utf8_lossy(&ended.stderr).trim().to_string()),
        }
    }
}

fn as_root() -> String {
    [FOLDERS, CHANGE].concat()
}

/// Nothing of the environment of the app reaches what may run as root.
fn output_of(mut command: Command) -> Result<Output, String> {
    command
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())
}

fn end_of(code: i32, message: &str) -> Result<ChangeEnd, String> {
    match code {
        0 => Ok(ChangeEnd::Done),
        OUTDATED => Ok(ChangeEnd::Outdated),
        FOLDER_REFUSED => Ok(ChangeEnd::FolderRefused),
        USER_CANCELLED => Ok(ChangeEnd::Cancelled),
        code if message.trim().is_empty() => Err(format!("exit code {code}")),
        _ => Err(message.trim().to_string()),
    }
}

#[cfg(test)]
mod tests;
