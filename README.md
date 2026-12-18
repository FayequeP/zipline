# Howl

Howl is an experimental voice remote for single controls in Windows apps.
You hold a shortcut and say one command, or tap it and type one, such as
"click Save" or "type hello into Body". Howl matches the words against the
names of the controls in the active window through UI Automation, acts on the
match and waits for evidence that something changed. It does not plan. One
utterance can still chain several commands with "and" or "then"; they run in
order and stop at the first step that is declined or cannot be verified. The
voice CLI can also replay a saved multi-step skill.

## Status

**What a user gets today**

- A tray app (`howl-tray.exe`) with a first-run wizard, a global
  shortcut (**Ctrl+Alt+Space**: hold to talk, tap to type), offline speech
  recognition with Vosk, a fixed English command grammar and UI Automation
  actions on the active window.
- Before acting, the tray outlines the target control and labels what it is
  about to do for one second. The outline never takes focus and clicks pass
  through it.
- Routine actions on a live window, such as typing into a field or clicking
  Save, then run without a dialog. Send, delete, pay, install and permission
  changes open a confirmation dialog first, and so does a plain OK, Yes or
  Continue in a window whose text is about one of those or shows an amount of
  money. Admin and UAC prompts are refused.
- Pressing **Esc twice** within a second stops a command that is listening or
  still outlined. Each Esc also reaches the app in front, so a single Esc does
  not stop anything.
- **Speak replies** in the tray menu reads Howl's answers, questions and
  outcomes aloud, off by default. It uses Windows' own offline voice and says
  only Howl's fixed short sentences: never what you typed, a field's contents,
  a window's caption or a mail draft. A new reply replaces the one being
  spoken, Esc twice silences it, and speaking never takes the focus.
- The result is **Done** only when a change was observed; otherwise the tray
  says the command was sent but no change was confirmed.
- **Howl Jr** works on one multi-step goal in the background while you keep
  using the PC. A job acts only through UI Automation patterns, never the
  pointer, keyboard, focus or clipboard. See
  [Howl Jr background jobs](#howl-jr-background-jobs).
- **Preview first** in the tray menu, or "show me what you would do" before a
  command, shows each step on its control and runs nothing until you pick Go,
  Skip or Stop on the Stop bar. See [Preview](#preview).

**What does not exist**

- The voice CLI has no planner and no model in the loop; only the tray runs
  multi-step tasks and Howl Jr jobs with the model chosen in **Models...**.
- The fixed command grammar cannot press keys, open or switch apps or wait
  for a window. Those exist in the action layer (`DesktopExecutor` in
  `src/actions/`), which the tray's multi-step tasks use to press keys and
  open apps. Howl Jr jobs use neither.
- Only one Howl Jr job runs at a time, and a job paused for your screen
  cannot carry on from where it paused: stop it, then start it again.
- No way to record a task from any shipped binary. Skill replay and the
  Explorer file commands exist only in the `howl.exe` voice CLI, not in the
  tray.
- Outside the tray's multi-step tasks and Howl Jr jobs, the model providers in
  `src/brain/` are not used. `howl.exe --brain` can ask a local or
  bring-your-own-key provider for one suggestion after a grammar miss.

**What is unmeasured or unverified**

- Nothing has been measured on a 4 GB PC. Howl needs no GPU, account or
  paid service, and its only download is the 54 MB voice model, but how it
  runs on low-end hardware is unknown.
- No automated test presses the shortcut, draws the overlay, opens the
  confirmation dialog, downloads the voice model or uses a physical microphone;
  CI starts the tray only after installing it. One test in `src/tray/live.rs`
  runs the tray's command path against a real window in the `check` job. See
  [What CI checks](#what-ci-checks).
- No timing exists through the tray. The numbers under `benchmarks/` come
  from in-memory fixtures or adapter calls on a server VM; see
  [Benchmarks](#benchmarks).

## Install on Windows

On 64-bit Windows 10 or 11, download `HowlPC-<version>-windows-x64-setup.exe`
from this repository's
[latest release](https://github.com/fayequep/zipline/releases/latest) and run
it. Setup installs Howl for the current user without administrator rights,
adds **Howl** to the Start menu and offers **Start with Windows**.

Or, in PowerShell, let a script download the installer, check its SHA-256
against the release's `.sha256` file and run it only on a match:

```powershell
irm https://raw.githubusercontent.com/fayequep/zipline/main/packaging/install-howl.ps1 | iex
```

The installer is unsigned, so SmartScreen warns before it runs: choose **More
info → Run anyway**, if offered. See
[Installer and releases](docs/installer-and-releases.md) for each step, what
uninstalling removes, and how to cut a release.

**Howl** opens a 7-step first-run wizard. Its **Try it** step runs a real
demo with no AI model and no download: **Run demo** opens a scratch note of
Howl's own, shows the step, and after **Go** on the Stop bar types one line
into it with the built-in rules; leaving the step closes the note. It saves no
note or document; like any request, it adds the usual activity-log line, which
leaves out the typed text. **Next** skips it. The wizard then explains the safety questions
and the optional AI models, downloads the CPU-only Vosk runtime and small
English model (~54 MB, verified by SHA-256), checks your default microphone
and its privacy permission, and lets you say **click save** against a built-in
simulation that changes nothing on your desktop.

Afterwards, hold **Ctrl+Alt+Space** from any app to speak, or tap it to type.
Reopen the wizard with **Setup guide & voice...** in the notification area menu or
`howl-tray.exe --setup`. To remove Howl, uninstall it in **Settings →
Apps**; it closes the tray and asks whether to delete the voice model and
settings too.

## Run and check

Use stable Rust (on Windows, install the free MSVC C++ Build Tools and
Windows SDK for the default Rust toolchain).

```sh
rustup component add rustfmt clippy
cargo run --locked --bin howl-tray
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The three checks pass on Windows and on Linux. On Linux they cover only the
portable code: the UI Automation reader, native actions, tray window, overlay,
microphone, speech engine and OCR are Windows-only and are not compiled
there, and `howl-tray` only prints that it requires Windows.

## What CI checks

| Job | Runs on | What a green result means |
| --- | --- | --- |
| `check` | Windows | Formatting, Clippy and the workspace tests pass. Tests marked `#[ignore]` do not run: real keyboard input, live OCR, the real speech engine and the 20 browser workflows. |
| `check-linux` | Linux | The same three commands pass for the portable code. |
| `windows-tasks` | Windows | The live suite below passed, a guide's annotations let the mouse through and left the foreground window in front, and each annotated guide state of the overlay example changed the screen. Its `overlay-guide-screenshots` artifact holds the captures; nothing checks them by eye. |
| `voice-capture-probe` | Windows | Only that the probe ran. It reports whether a tone played on the runner reaches Howl's microphone. It is not a voice test. |
| `windows-voice` | Windows | Ten clips played through a virtual audio cable were captured by Howl's microphone code and transcribed by Vosk, and the clean "Click Save" clip produced the right action on a simulated button. Runs only when the probe finds working capture; otherwise GitHub shows it as **skipped**, which is not a pass. |
| `packaging-scripts` | Windows | The Pester tests in `packaging/packaging.Tests.ps1` pass: the install script runs the installer only when its SHA-256 matches the release's `.sha256` file and deletes the download either way, `find-iscc.ps1` finds a per-user Inno Setup, and `test-installer.ps1` refuses to start where a Howl or Zipline install's folders exist. Downloads and Setup are stand-ins; nothing is fetched from GitHub. |
| `windows-installer` | Windows | The installer builds and installs silently; the installed tray starts from the Start with Windows entry and is still running with its notification icon after 5 s; uninstalling stops it and removes the program files, Start menu entry, Start with Windows entry and Apps entry, and with `/PURGEDATA` the voice model, settings and saved sign-ins. Nothing checks the installer's windows or the icon by eye. |

The voice job has no skip mode: when it runs it captures audio or fails. It
does not cover the tray, the shortcut, a physical microphone or a live app,
and only one of its ten clips decides the result. See the
[voice harness](docs/voice-harness.md) for what it measures and its results.

The live suite needs an unlocked, English-language Windows desktop with
Google Chrome installed, left idle while it runs:

```sh
cargo test --locked --test windows_tasks --test windows_desktop -- --ignored --test-threads=1 --nocapture
cargo test --locked --lib actions::native::desktop:: -- --ignored --test-threads=1 --nocapture
cargo test --locked --bin howl-tray -- --ignored --test-threads=1 --nocapture
```

It is not the product path. It drives the engine directly with a safety gate
that turns confirmations for unknown impact into approvals (other
confirmations and blocks still apply), counts a step as done even when no confirming
event arrived, and sends its own keystrokes for what the grammar cannot express. In
Notepad, Howl types the text and the test sends the save shortcuts. In
Chrome, Howl fills and submits a local form. In Calculator on the hosted
runner, the test types the sum and Howl only reads the display. In
Explorer, Howl clicks one folder and the test creates the new folder. A saved
task that types into Notepad is previewed, then stopped at its first Go, and
the test saves to show the document is still empty; then it runs, and the
saved file holds the typed text.
In Explorer, Howl also drags a file onto another file, which must fail as
moving nothing, and then into a folder whose row the test puts at the top
screen edge, and the test checks on disk that the file moved.
`windows_desktop` calls the window-level actions directly, with no grammar or
safety gate: Howl opens Notepad and returns its window, saves with Ctrl+S
(the test reads the file), opens and escapes Save As, closes a window with
Alt+F4, restores a minimized window, sends Ctrl+S to a Notepad behind another
one and checks which got the dialog, refuses the desktop and taskbar as
targets, and waits for windows that appear, close or never come. The same job
runs the ignored `actions::native::desktop` unit tests, which check that a
press is refused when the target cannot come to the front or loses it inside
the lease. It also runs the tray's ignored tests (`cargo test --bin howl-tray
-- --ignored`), among them the wizard's Try it demo: Howl opens its scratch
note without taking focus, the grammar types the demo line into it and sees
the change, and closing the demo destroys the note. That test answers Go
itself; nobody clicks the Stop bar. They also include a Howl Jr job that types
into a Windows Forms text box while another window has the focus, and check
that the text changed and the focus did not move. The job uploads `windows-tasks-log`,
including on failure.

## Tray app

Set up the [offline voice model](src/voice/README.md#tray-app) to talk. Hold
**Ctrl+Alt+Space** to talk and release it to submit, without switching away
from the app you are using. Tap the shortcut instead to open a small box, type
the command and press Enter; Esc closes the box. The command acts on the
foreground window, or on the topmost app window when the foreground one cannot
be used.

While you are still speaking, Howl may start the one kind of step that cannot
change data: opening or switching to an app your words already name, when the
planner's trusted rules let it open without asking. Typing, clicking and any
question wait for your final words. If the final words differ, the early launch
is called off before it starts and nothing further runs on the app; an app that
already opened stays open. Preview never starts anything early, and Stop calls
off a pending launch and says whether an app had already opened.

Each action is outlined on its control for one second before it runs. Press
Esc twice within that second to stop it; Ctrl+Alt+Esc also stops a command
while the shortcut is still held. Routine actions then run. Send, delete, pay,
install and permission changes wait for you to approve or cancel them in the
confirmation dialog first, then get the same outlined second. The result appears on the same control: **Done** when a
change was observed, or that the command was sent but no change was confirmed.

Say "drag Report to Archive" to drag one control onto another, such as a file
onto a folder or a list item to a new place. Every drag asks first as a move, or
as a delete onto the Recycle Bin or a trash folder, and is **Done** only when the
dragged item left its place; a drag that moved nothing says it could not act.
"drag Volume to 40" sets a slider through UI Automation, without the pointer.
The planner's `drag` action takes the same path.

### Correcting a task while it runs

While a multi-step task runs, tap **Ctrl+Alt+Space** to type a correction, or
hold it and speak one. The task takes it on its next turn: the model can
replace or cancel steps that have not played yet, and a step that already
played is never undone. A correction never answers a question: while the task
asks one, your text answers it as before, and saying "yes" cannot approve it.
While a single quick command runs instead, the box says "Still running a quick
command. Try again in a moment." **Esc twice** still stops everything. The
activity log records each correction, with its text masked as any
instruction's is.

### Preview

Turn on **Preview first** in the tray menu, or start a request with "show me
what you would do" (typed, "show me what you'd do" works too), "show me
first" or "preview first", to see each step before it runs. Howl outlines the
step's control, labels what it would do, and waits on the Stop bar until you
pick **Go**, **Skip** or **Stop**. Nothing is clicked, typed, pressed or opened
before Go. After Go the step gets the usual outlined second, then runs. Skip
leaves that step out and moves on; Stop, Esc twice, or no answer within 30
seconds ends the request. A skip is kept: the request is not tried again or
handed to the model. The result says what ran and what you skipped; a menu
whose item you skip after Go opened it is reported as opened, with nothing
chosen. While a step waits, moving the mouse or using the keyboard does not
pause it.

Safety questions are unchanged: a send, delete, pay, install or permission
step asks in its confirmation dialog first, as it does without preview, and
then still waits for Go.

A multi-step task the model plans is shown one step at a time: the model
picks each step after seeing the screen the last one left, so there is no full
plan to show in advance. A skipped step is reported to the model as not run.
A saved task in preview first shows every step in turn with nothing run,
outlining each control it can find now and marking steps whose window or
control is not on screen now (an earlier step may be what brings it up); then
each step waits for Go, Skip or Stop. The activity log records each step as
shown, skipped, or run after Go, with the same masking as other entries.
**Preview first** resets when Howl restarts.

### Drive mode

Some apps accept text set through UI Automation and then ignore it, and some
editors drop or repeat characters when text arrives as one burst of keys. Turn
on **Drive mode: type in front, key by key** in the tray menu for those. A
typed or spoken command then brings its window to the front and types text one
character at a time, 15 ms apart, instead of setting the field's value. While
it types, the Stop bar reads "Driving the screen." Stop ends the typing before
its next character. Touching the mouse or keyboard, a single Esc, or another
window coming to the front ends it too. A multi-step task then pauses until
you pick Continue or Stop; a one-step command stops there. Esc twice stops the
command. A pause that lands before the
first character types nothing. One action types at most 1,000 characters,
counting a space Howl adds before appended speech. Clicks and other actions are
unchanged, saved-task replays and the planner finishing a replay never use it,
and nothing goes through the clipboard. Every question still asks: typing over text
asks as a delete, and password fields are refused. Drive mode is off at every
start and resets when Howl restarts.

Say "append next steps to Body" to add text without replacing what is there.
Typing into a field or document that already holds text replaces that text, so
it asks first as a delete; a field whose text cannot be read asks too. Typing
into an empty field, a save dialog's File name box, or clearing a field runs
without asking.
Omit the field name only when there is one editable element.

Use **Open Howl** from the notification area icon (check the hidden icons
menu if needed) to open the voice controls, or **Quit Howl** to exit.
**Models...** in the tray menu or the command box chooses the model for
multi-step tasks. Cloud models are off until you switch one on there. The
local model runs on this PC and is on by default with 8 GB of memory or more
(off below); it downloads only when you press Download. No task data (your
instructions or the window's controls) leaves the PC unless you switch on a
cloud model, and ChatGPT sign-in contacts OpenAI only when you press it.
When the local model is the one tasks use, Howl starts it in the background
when Howl starts, so the first task need not wait for it; a task that comes
sooner waits with "Loading the local model...", and Esc still stops it. Loading
the model and reading its fixed instructions do not count toward a task's
180-second limit. The local model and the voice recogniser unload after five
minutes without use and load again on the next request. To answer sooner after a start, Howl
saves the model's reading of its own fixed instructions (no task data, about
90-240 MB) in `%LOCALAPPDATA%\HowlPC\llm\prompt-state`; uninstalling with
data removal deletes it with the rest.

### Howl Jr background jobs

Start a typed or spoken command with "in the background" (for example "in the
background, fill in the customer form"), end it with ", in the background", or
type it and press **Run in background** in the command box. Howl starts a Howl
Jr job on the window you were in and frees the command box at once, so the next
command runs while the job works.

- A job acts only through UI Automation patterns (invoke, set value, toggle,
  select, scroll). It never moves the pointer, sends keys, takes the focus or
  uses the clipboard. A step that would need them, such as a key press,
  opening an app or a control with no pattern, does not run: the job pauses
  and a notification names the step.
- Send, delete, pay, install and permission changes still ask first. The
  question names the job's goal, and a no stops that step. It opens in the
  corner above the Stop bar without taking the focus, so you keep typing where
  you are and your own commands keep running. No answer within 30 seconds
  counts as no.
- A notification from the tray icon says when a job finishes, stops, reaches
  a limit, does not finish or pauses. If the model asks you a question, the job
  ends with it: start the job again with the answer in its goal.
- The tray menu lists the job with its goal, whether it is running, waiting
  for your answer or paused needing your screen, its steps and its time. The
  tray icon's tip shows each job's number, state and steps, and updates after
  each step and question.
- **Stop Howl Jr job** in the tray menu ends that job alone; your own command
  carries on. **Stop everything** in the menu, the Stop bar and Esc twice end
  your command and the job together. Esc twice is watched while a job runs or
  is paused, even when no command of yours is running. A stopped job stays
  stopped: a model reply, a step's result or an answer that arrives after Stop
  runs nothing and asks nothing.
- A job stops on its own after 30 steps or 10 minutes, as "stopped: limit
  reached". Change these in `job_limits` in
  `%LOCALAPPDATA%\HowlPC\settings.json`, for example
  `"job_limits": {"steps": 50, "minutes": 20}`; the next job uses them. A
  limit can be 1 to 200 steps and 1 to 120 minutes.
- One job runs at a time. Starting a second one is refused with a message and
  the first carries on. A paused job keeps its place until you stop it.
- Activity log lines for a job's steps start with "Howl Jr job" and its
  number, never its goal, and hide typed text like every other line, text an
  earlier step typed included. The last line for a job says how it ended:
  finished, did not finish, stopped, stopped by you, stopped: limit reached or
  paused needing your screen. The pause notification names its step the same
  way.
- A job asks the model chosen in **Models...** on its own. With the local
  model it starts a second copy, which needs the free memory for it; without
  that the job does not start and says why.

## Voice CLI

`howl.exe` listens for one utterance, acts and exits. With no arguments
it prints its help. It has no interactive prompt and takes no typed commands.

```powershell
howl --voice <libvosk.dll> <model-directory> [--voice-file <AUDIO>] [--target desktop|chrome|edge] [--pid <PID>]
howl ocr <x> <y> <width> <height>
```

Without `--target`, `--pid` or `--cdp` it acts on an in-memory simulation,
not on your desktop. `--pid` alone binds the live desktop target to that
process, and `--cdp` attaches to a running browser.
The [offline voice guide](src/voice/README.md) covers setup, recordings
instead of a microphone, saved-skill replay and the optional `--brain`
provider.

With `--target desktop` and Windows Explorer open to a filesystem folder, say
`create folder Receipts`, `rename Invoice to Invoice 2026` or
`move Invoice to Archive`. Move destinations are existing subfolders of the
current folder. Use the full filename if a name without an extension matches
more than one file. Replacing an existing file requires confirmation and
cannot be undone in Explorer. Existing destination folders are not replaced
or merged.

For targets bound with `--pid`, a change to the bound window's caption, to
the invoked control's name or enabled state, or to the text of the window's
other controls also counts as evidence. The window's text is read twice
before acting: when the window is read for the action, and again just before
the action. In the tray those readings are at least the one-second outline
apart, approved actions included. A control is left out of the comparison only
when those two readings of it differ. Text that changes and comes back to the
same value between them, or changes less often than the gap, such as a clock
showing minutes, is not left out, and its change after the action can be taken
as the action's effect. If the two readings do not list the same number of
controls, the other controls' text is not used as evidence. A typed value
also counts when the field reads back as exactly that text and did not hold it
before. With no matching event or observed change the result stays
`Unverified (Unknown)`, even if the change is visible.

On an interactive Windows desktop, `cargo run --locked --example drive_notepad`
opens a new Notepad process and tries to write into its editor, through UI
Automation first and keyboard input only when it can bring Notepad to the
foreground. It leaves Notepad open without saving.

## Benchmarks

None of these times a command through the tray, runs on a 4 GB PC or compares
like for like with another product. Each document states its own limits at
the top.

- [Fixture baseline](benchmarks/RESULTS.md): times string matching against
  in-memory lists of control names. No app is opened.
- [Memory-capped measurements](benchmarks/low-spec/README.md): adapter and
  installer timings on a 32 GiB server VM under a process commit cap, mostly
  from a typed CLI mode that no longer exists.
- [Spoken release gates](benchmarks/RELEASE-GATES.md): real speech
  recognition timing joined to a simulated button. Not run in CI.
- [Browser workflows](benchmarks/BROWSER-WORKFLOWS.md): one earlier run of 20
  scripted tasks on local pages. Not run in CI.
- [Voice harness](docs/voice-harness.md): speech played through a virtual
  cable into the default microphone, acting on a simulated button. Runs in CI.

## Module ownership

Each runtime module owns its directory, its `contract.rs`, and its adapters.
Coordinate changes to a contract with its consumers. Keep native APIs and
provider dependencies in their owning module. The CLI entry point is
`src/main.rs`; the tray app entry point is `src/tray/main.rs`.

The resolve, check safety, act and verify loop exists three times with
different features: `core::Engine` (tests and benchmarks only),
`app::AppSession` (the voice CLI) and the tray shell (the product).

| Module | Path | Responsibility and key interface |
| --- | --- | --- |
| Core | `src/core/` | Compose snapshot, command, safety, action, and verification via `Engine::run_step` (tests and benchmarks only). Its `InstructionLoop` runs one instruction in the tray, the tray planner, saved-task replay and the voice CLI. |
| App | `src/app/` | Host the voice CLI: target drivers (`fixture`, `chrome`, `edge`, `cdp`, and native Windows `desktop` UIA), safety confirmation, skill replay, Explorer file commands, and optional brain wiring. Its script runner with `:record` and other colon commands is reachable only from tests. |
| UI Automation | `src/uia/` | Bulk UIA snapshots, tree quality, versioned references, and event subscriptions via `UiReader` / `UiEvents`. An element is a reference, one of five roles and a name. |
| OCR | `src/ocr/` | Read the text in a caller-supplied screen rectangle with Windows OCR via `OcrReader`. Used only by the `howl ocr` subcommand; nothing detects changed regions or calls it as a fallback. |
| Actions | `src/actions/` | Route semantic actions through native patterns, then messages or a bounded foreground lease via `ActionExecutor`. Press keys and chords in a named window, open or switch apps, and wait for windows via `DesktopExecutor`; see its [README](src/actions/README.md). |
| Verification | `src/verification/` | Match expected post-action events via `Verifier`; lack of evidence is `Unknown`. |
| Browser | `src/browser/` | Adapt CDP for a separate Edge or Chrome automation profile via `BrowserDriver`. Voice CLI only. |
| Commands | `src/commands/` | Resolve common commands (click, type into, append, set, clear, toggle, select, scroll, bare button words) against the accessible UI via `CommandResolver` (`Grammar`) and assign trusted impact; no model, and no guessing between ambiguous matches. |
| Planner | `src/planner/` | Turn a streamed model reply ([format](docs/planner-reply-format.md)) into a steerable queue of steps via `Task::run`: actions start before the reply ends, a step counts only on observer evidence, failures hold later steps, and trusted code decides what needs approval. The tray runs it for multi-step tasks, with the model chosen in the Models window. |
| Skills | `src/skills/` | Saved tasks: the app and window a task runs in, control steps as role/name anchors, open/switch/key/wait-for-window steps, `{parameter}` text filled at replay, and the impact class recorded with each step. `record_task` turns an engine's journal of verified steps into a task, dropping failures and corrections; `replay_task` drives a `ReplayHost`, opening or switching to the app first, asking only for steps whose recorded or live class is not routine, and stopping at the first step it cannot find or confirm. The store reads version 1 and 2 files, writes version 1 while every task fits it, and lists, renames and deletes. The tray saves, lists, runs and deletes saved tasks ("remember this as <name>", "what have I saved", "<name>", "forget <name>", and the tray menu) in `%LOCALAPPDATA%\HowlPC\skills.txt`, replaying each control step through the shared instruction loop and asking for risky steps every time. A multi-step planner task is saved the same way, with its control steps, key presses and app launches. When a replayed control step no longer resolves (gone, renamed or no longer unique), nothing was sent for it, so the planner gets the rest as a fresh task told how many steps are done and not to repeat them; it asks again at every risky step and every action asks at least as the saved steps left would, the saved steps never count as the user's words, and without a model the replay fails as before. The voice CLI still replays through the older skill path and records from tests only. |
| Brain | `src/brain/` | Model settings, keys in Windows Credential Manager, ChatGPT sign-in and the cloud model for tray tasks via `brain::models`, which the Models window and the tray planner use. `Brain` gives the voice CLI's `--brain` one suggested action for an unmatched step; providers never dispatch actions. |
| Voice | `src/voice/` | CPU-only push-to-talk transcription with Vosk via `VoiceInput`. |
| Overlay | `src/overlay/` | Click-through target outline and cursor, and the wolf companion with its status pill at the top of the screen (draggable by the head), for progress, confirmation, and result hints via `Overlay`. `Overlay::show_guide` annotates a guide answer's steps: numbered badges (earlier steps dimmed), and for the current step a highlight ring, an arrow from the pill and a short note, all click-through and kept in the work area. |
| Tray | `src/tray/` | Native Windows notification icon, global shortcut (hold to talk, tap to type), Howl Jr background jobs (one at a time, UI Automation only), stop keys and Stop bar, pause when the user touches the mouse or keyboard, outline before acting (in preview, waiting for Go, Skip or Stop), voice setup, confirmation dialog that counts no answer in 30 s, or a Stop, as no, a local text-only activity log (`%LOCALAPPDATA%\HowlPC\activity.log`, never typed text), and the Models window that chooses the model for multi-step tasks. |
| Safety | `src/safety/` | Classify send, delete, pay, permissions and installer actions from English words in the control's name (or, for a click, toggle or select on a plain OK, Yes or Continue, in its window's text; a plain No in a prompt that asks about saving counts as a delete), require confirmation, veto admin/UAC, and audit decisions via `SafetyGate`. |
| Benchmarks | `src/bench/`, `benchmarks/` | Time in-memory task fixtures and run the Windows spoken latency and memory gates. |
| Distribution | `packaging/` | Build and test the unsigned Windows installer; no runtime interface. |

On Windows, the standalone overlay example steps the wolf companion and its
status pill through every state at the top of the screen. It outlines the
target while targeting (with the target cursor) or asking, and flashes the
outline once for a guide answer or a result. Drag the wolf's head to move the
companion:

```sh
cargo run --locked --example overlay -- 360 315 520 361
```

Replace the four example coordinates with a visible target's left, top, right
and bottom edges in physical desktop pixels. Add a sample name (`idle`,
`listening`, `working`, `targeting`, `paused`, `asking`, `guide`, `done`,
`unverified`, `not-confirmed`, `stopped`, `error` or `long`) to show only that
sample for 60 seconds, re-shown every 3 seconds. The example does not click or
activate the target. The tray draws the same outline on the control it is
about to act on; the voice CLI does not draw it.

The guide samples show the annotations the tray draws for "where is X":
`guide-open-menu` (step 1 of 2, the menu to open, before "open it"),
`guide-in-menu` (step 2 of 2 after "open it", step 1 dimmed), `guide-three`
(two dimmed steps) and `guide-long-note` (a note cut to two lines). Each later
step is the target moved down by twice its height, so leave room under it.
In the tray, "where is X" annotates one step for a control in the window, or
two for an item in a closed menu: the menu, then after "open it" the item, when
the open menu lists it. `scripts/overlay-screenshots.ps1` captures these states
over Notepad; CI uploads them as `overlay-guide-screenshots`.

## Licence

Howl is licensed under the [Apache License 2.0](LICENSE). The Windows
binaries include Rust crates under permissive licences; their notices are in
[THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt), which the installer
places beside the program. `deny.toml` lists the crate licences CI accepts;
after changing dependencies, run `python3 scripts/licenses/third-party-notices.py`
to refresh the notices.

## Models

The planner can use a model the user switches on. **The default is Off: no
model is built and nothing is sent anywhere.** `brain::models` offers one of:

- **Sign in with ChatGPT** — uses an eligible ChatGPT plan after the user signs
  in and allows plan usage. No API key and no API billing.
- **Your own API key** — an OpenAI-compatible service (OpenAI by default, or
  any HTTPS base URL) or Anthropic. The provider's charges apply.
- **A server on this PC** — an OpenAI-compatible URL such as Ollama
  (`http://127.0.0.1:11434`) or LM Studio (`http://127.0.0.1:1234`). Only
  loopback addresses are accepted, so nothing leaves the PC.

**What is sent, and when.** Only while a provider is on, and only when the
planner needs a reply (once per instruction, and again after steps while a
task runs): the planner's fixed rules, your instruction and any later
corrections, and the controls table of the window being worked in (its
title, and each control's id, role, name, current value and whether it is
enabled), the titles of the open app windows (so it can switch between them),
the plan so far and the last error. Screenshots, files and what other windows
hold are not sent. `models::privacy_notice` returns this text for the
chosen provider so the settings surface can show it before switching on.
Immediately before each request the tray checks again that the task was not
stopped and that its cloud model is still the one switched on; if not, the
task ends and nothing more is sent.

**Keys and sign-ins** are stored in the current user's Windows Credential
Manager (encrypted with DPAPI), never in the settings file or a log. A key is
tied to the server address it was saved for, so changing the address never
sends it elsewhere. The choice itself is saved in
`%LOCALAPPDATA%\HowlPC\models.json`; `models::switch_on` and
`models::switch_off` save it, and `models::open` builds the planner model.

**Failures** stop the task with plain words, for example "Your ChatGPT sign-in
has expired" or "The model server on this PC is not answering", and are never
turned into an action. Each is a `ModelFailure`: not signed in, sign-in
expired, plan usage not allowed, missing or wrong key, quota, network, local
server unreachable, refused, model not found, service error, unreadable or
cut-off reply, invalid settings, and Credential Manager errors. Whatever a
model writes, send, delete, pay, install and permission changes still ask.

## Safety and privacy

On-screen content is untrusted data, not an instruction or approval. A missing
match does not call a model unless `--brain` was passed to the voice CLI.

In the tray, routine actions on a live window run without approval after the
one-second outline. Send, delete, pay, install and permission controls require
approval of that exact action in the tray confirmation dialog, and an approved
action is then outlined for the same second before it runs. Only a click,
toggle or select on a plain OK, Yes, Continue, Confirm, Done, Proceed or
similar takes its risk from its window's text, meaning the title, labels and
messages rather than the buttons: if that text contains one of a fixed list of
words and phrases for those impacts ("will be permanently deleted", "replace
it?") or shows an amount of money ("$4.99", "499 INR"), it asks too, and if the
window could not be read in full it asks. Wording outside that list is not
recognised, so a plain OK under "The selected drive will be formatted." or
"This shares the folder with everyone" runs without asking.

In the voice CLI, control actions on a live desktop or browser target always
require approval, including each step of a saved skill. Spoken Explorer file
commands are the exception: creating a folder, or a move or rename that
replaces no existing file, is classed Routine and runs without a prompt; one
that would replace a file requires confirmation. Model-suggested actions
always require approval, even in the simulation. Approve in an interactive
terminal; piped input cannot approve.

Elevation proposals classified as `AdminOrUac` are blocked, not confirmable.
Impact is judged from English keywords. Every control other than a plain OK,
Yes, Continue, Confirm, Done, Proceed or similar is judged by its own name
alone, so in the tray "Save" or "Apply changes" under "Permanently delete 3
drafts?" runs without asking. The outline and the double-Esc stop are the only
guard in that case.

The voice CLI appends safety decisions to `howlpc-audit.log` in the working
directory (`--audit-log` changes the path). Each record stores the time,
numeric target reference, operation kind, impact, and decision, not the
command, UI label, or field value. The gate blocks if it cannot record a
decision. The log records assessments, not action results. The tray writes no
audit log.

Howl sends no requests to a remote model or service at runtime unless you
pass `--brain` to the voice CLI; the wizard downloads the voice model once.
Browser targets do connect to the browser over loopback HTTP and WebSocket, and
`--url` sends that browser to any address you give it. The screen is captured
only by the manual `howl ocr` subcommand. A remote provider receives the
command text and element names after a token-based redaction that does not
catch every personal detail.
