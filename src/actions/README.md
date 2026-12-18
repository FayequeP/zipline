# Actions

Two executors carry out actions:

- [`ActionExecutor`](contract.rs) acts on one UI Automation element: invoke, set or
  append text, toggle, select, scroll. It uses the element's pattern first, then a
  window message for a classic control that has none, and real input only under a
  250 ms foreground lease. On `Route::Drive`, which the user
  turns on, text skips the pattern and is typed in front one character per
  `SendInput` call, `input::TYPE_GAP` (15 ms) apart, at most 1,000 characters. The
  lease then lasts as long as the typing. `input::drive` checks before every key,
  the first included, that the window is still in front and that the app's
  `input::DriveControl` (the tray's Stop and pause) has not halted the command;
  held keys are let go, and an early end the user did not ask for pauses the
  command. An action with `Route::BackgroundOnly` never falls back to real input:
  when neither a pattern nor a window message carries it, it fails as
  `NeedsForeground`. That route also turns off UI Automation's own focus move
  before a pattern call (`AutoSetFocus`), so the user's focused window stays in
  front.
- A window message stands in for a missing pattern on a classic control, and only
  when the control has none of the Invoke, Toggle or Value patterns that the
  operation did not already try: a click for invoke or toggle on a `Button`,
  `WM_SETTEXT` for a value on an `Edit`. The
  native window class and style decide, never the reported UI Automation control
  type, which a provider may get wrong: a push or check button style gets a
  click, a check box is set to its toggled state and then reported, and any other
  class - `Static`, a rich edit, a custom class - gets nothing. It goes only to a
  child window of the target window, owned by the target's process, and the
  element must be of that process too, and a click's notification goes only to a
  parent that is the target window or its descendant, in the target's process.
  The pointer never moves and focus is never taken: a click is the `WM_COMMAND`
  with `BN_CLICKED` the control would send its parent, never `BM_CLICK`, which
  delivers a mouse press and moves the keyboard focus. An automatic check box is
  set to its toggled state first, a manual one is left to its app, and a check box
  that did not change is not reported as acted on. A password or read-only edit is
  never written. No key is ever sent this
  way, so a shortcut with modifiers cannot be posted. `WM_SETTEXT` is sent, since
  the system copies a string across processes only for the `SendMessage` family,
  with a 1 s timeout whose expiry is reported as interrupted because the control
  may still act. The usual event check then decides whether the effect was seen.
- [`GestureExecutor`](gesture.rs) clicks (left, right, double), drags from one
  control to another, and opens menus to choose an item. Run gestures through
  `gesture::run`, never the executor directly: see [Gestures and menus](#gestures-and-menus).
- [`DesktopExecutor`](desktop.rs) acts on a top-level window: press a key or chord,
  open an app, switch to a window, wait for a window. `NativeDesktop` runs these
  on Windows; `FixtureDesktop` simulates them in memory for tests.

## Window-level actions

A window is named by a `WindowRef` (handle, process and thread) or a `WindowQuery`
(title and/or process). A query must match exactly one visible app window; several
matches fail as `Ambiguous` with the candidates, so the caller can pick one. A
`WindowRef` whose window closed, was hidden, or whose handle now belongs to
another thread fails as `StaleWindow`. References and queries share one window
policy (`is_target_window`): the desktop, the taskbar and other shell windows,
cloaked, tool and non-activating windows, and every window of Howl's own process
(such as its confirmation dialog) are never listed, and a reference to one fails as
`NotAppWindow`. Windows are listed with `EnumWindows`; a failed scan is an error or,
inside a wait or a press report, no evidence, never a short list. Refusals and impossible requests are
errors. An action that ran is reported with what was observed, and
`DesktopReport::verification` turns that into `Verified` or `Unknown`.

| Action | What it does | Evidence in the report | `Verified` when |
|---|---|---|---|
| `Press` | Sends one key or chord to the named window under the foreground lease. The window stays in front. | Window-level changes within 1 s: target closed, a window of its process or owned by it opened, its title changed, the foreground moved. | Any change was seen. Typing, Tab and arrows change nothing at this level and report `Unknown`. A slow dialog (a cold Save As took over 1 s in CI) can appear after the report: follow with `Wait`. |
| `Open` | Launches a program by name or absolute `.exe` path, never elevated, and waits up to the timeout for its window. | The window and how it was attributed: the launched process, the program's name (launcher stubs), or an existing window reused. A new window tied to the launch by neither process nor name is never returned as its window; it is listed in `unattributed`. | A window was attributed. |
| `SwitchTo` | Restores the window if minimized and asks Windows to bring it to the front. | The foreground window afterwards. | The target, or a window it owns, is in front. |
| `Wait` | Polls for a matching window to appear, for none to match, or for one window to close; at most 60 s. | Whether it happened, the window involved, and the time taken. | The condition held. A timeout is an observed negative: `met: false`. |

### Rules the adapter enforces

- Keys go only to the named window. Before input, the window must be resolved, not
  minimized, enabled (a window behind a modal dialog is disabled: target the dialog),
  and in front within the lease. The user must not be holding Ctrl, Shift, Alt,
  Windows or a mouse button. If Windows accepts only part of a chord, the remaining
  key releases are sent so no modifier stays held.
- Every keyboard and mouse event this layer sends carries `SYNTHETIC_INPUT_TAG` in
  `dwExtraInfo`, so a low-level hook can tell Howl's input from the user's with
  `is_synthetic_input`.
- A key press does not restore the previous foreground window: queued input cannot
  be recalled, and a dialog the keys opened should stay in front.
- Chords hold Ctrl, Shift and Alt only. The Windows key and desktop-wide shortcuts
  (Alt+Tab, Alt+Esc, Ctrl+Esc, Ctrl+Shift+Esc, Ctrl+Alt+Delete) are refused, since
  they do not go to the target window.
- App names are letters, digits, spaces, `.`, `-` and `_`. They resolve
  through App Paths, then System32, the Windows directory and absolute `PATH`
  entries, never the current directory, so a URL, document or command line cannot pass
  as an app. Paths must be absolute `.exe` files. No arguments are passed.
- `AppSpec::Shell` opens through the Windows shell, with no arguments: a Start menu app
  (`shell:AppsFolder\<id>`), an existing folder or document, an `https:` link or a
  `mailto:` draft, which the mail app opens and never sends. Build it with
  `open::resolve`, which reads "open X" the way people say it: a link, mail draft,
  known folder (Downloads, Documents, ...) or existing drive path first; for an app
  name, its open window (so opening a running app switches to it), then its Start menu
  entry by exact name, then App Paths and `PATH`. Network shares and other schemes are
  refused, and a name several windows or Start menu apps share is refused as ambiguous,
  so nothing opens on a guess. The window is found by the process the shell started, or
  by a new window showing the item's name (`Attribution::Title`); a link opened in a
  running browser shows none, which is no evidence either way.

## What a safety classifier needs to know

The adapter knows the key and window, not what the key means to the app. Classify
from the chord, the target window's title, class and process, and the app's state.

**Press**

- *Not routine:*
  - **Alt+F4, Ctrl+W, Ctrl+F4, Escape.** They close a window or tab, or cancel a
    dialog. An app with unsaved work may prompt or discard it.
  - **Delete, Shift+Delete, Backspace, Ctrl+X.** They delete the selection. In
    Explorer, Delete recycles files and Shift+Delete deletes them permanently.
  - **Enter, Space or Alt+<letter> on a dialog.** They press the default or focused
    button, which may be OK on "Delete these files?", Send, Pay, Install or Replace.
    Treat any key into a window of class `#32770` (a standard dialog) or a titled
    confirmation as the button it would press, which the adapter cannot name.
  - **Ctrl+Enter, Alt+S in mail and chat.** These send messages.
  - **Ctrl+S.** It overwrites the file; on a new document it opens Save As.
  - **Ctrl+P.** It can print.
  - **F5 and Ctrl+R.** In browsers they reload and can resubmit a form.
  - **Ctrl+Z and Ctrl+Y.** They change content and are not always reversible.
- *Routine:* Tab, Shift+Tab, arrows, Home, End, Page Up and Down, Ctrl+F, Ctrl+C,
  Ctrl+A, F1. Selection keys (Ctrl+A) only become risky with the key that follows.
- Input to a window running as administrator is dropped silently by Windows. The
  report then shows no change (`Unknown`), not an error.
- The adapter checks focus and held keys but not who owns the window. Keys into
  a terminal, Run dialog, PowerShell or a browser address bar run what is typed.
  Treat those targets as not routine.

**Open**

- Opening a viewer or editor, a known folder, a document or a mail draft is routine.
  A script, shortcut, registry file or package, or a link to one, is not. Opening a shell or admin tool (`cmd`,
  `powershell`, `pwsh`, `wt`, `regedit`, `mmc`, `taskmgr`,
  `control`), an installer, or an unknown path is not.
- Programs that need elevation fail with `LaunchFailed`; the adapter never elevates.
  A UAC prompt or "run as administrator" must stay blocked upstream.
- `Attribution::Reused` and `ProcessName` are weaker evidence than `LaunchedProcess`.
  Windows in `unattributed` are not evidence of the launch at all.
  Verify the title before acting further.

**SwitchTo**

- Changes only which window is in front. It is routine, but a later key press goes to
  this window, so classify that press against it.

**Wait**

- Has no side effects and is always routine. A wait that timed out did not happen;
  do not continue as if it had.

**Focus**

- Sets the keyboard focus to the control, bringing its window forward under a bounded
  lease that is not restored afterwards, since the focus is the point. It runs only in
  the foreground and is routine: it activates nothing, and the action that uses the
  focus is classified on its own.

## Gestures and menus

| Gesture | Pattern first | Input otherwise | `Verified` when |
|---|---|---|---|
| Left click | Invoke | left click | the window changed: title or text, a window of its process opened or closed, or the foreground moved |
| Double click | Invoke on list, tree and data items (their default action) | two left clicks | as left click |
| Right click | ShowContextMenu | right click | a menu of the process with an item is open |
| Drag | none: UI Automation has no pattern that drops one element onto another (Drag and DropTarget only describe a drag) | press, glide, release under a 3 s lease | the dragged item, by its UI Automation runtime id, left its place: gone from its container, or moved so it now sits next to the drop target where it was not next to it, or not on that side, before, while every other item kept its order. Other items crossing it, or only the target moving, do not count. A drop that copies counts when the drop target now holds one more control named like the item. The window's title, its text, a clock or a window opening are not enough. Waits up to 3 s |
| Drag a slider to a number | RangeValue | none: a value outside the slider's range, a read-only slider or one without RangeValue is refused | the slider reads back the value |
| Open a menu | ExpandCollapse (menu bar items, menu buttons, combo boxes), ShowContextMenu for a context menu; nothing for a plain list, tree or grid, whose items are on screen | left or right click | the opener is expanded or a menu of the process with an item is open |
| Choose an item | SelectionItem for combo and list items, Invoke for menu items | left click on the item (never in a plain list: an item without SelectionItem is refused) | the menu closed and the combo item is selected, or the window changed from how it was before the menu opened; for a plain list, the item is selected |

Each check waits up to 1 s unless the table says otherwise. The window is read for
comparison after Howl brought it forward and just before it acts, so neither bringing
it forward nor a menu closing again counts as the effect. A gesture that ran without
its effect is reported, not retried: `GestureReport::verification` is then `Unknown`
(not confirmed). A drag or slide without its effect is a failure instead
(`GestureError::NothingMoved`), never done.

### Rules `gesture::run` enforces

- Every control a gesture touches is assessed exactly as a click on it: an
  `Operation::Invoke` proposal through `assess_resolved_target` and the safety gate.
  A drag assesses both ends, and a drop onto a recycle bin, trash or deleted-items
  folder (`commands::drop_impact`) always asks as a delete too, whatever else the
  folder's name asked about; when nothing else asked, it asks once as `Impact::Move`,
  since a drop moves what is dragged, as a file into another folder.
  A menu choice assesses the opener before opening and the
  item before choosing, as a button of the window: with the window's text and without
  the menu's other items. "Delete" in a context menu asks like a Delete button does,
  "Continue" in a menu of a window that says the card will be charged asks as Pay, and
  Block refuses before any input.
- A menu item is chosen only when its name equals the name the user gave (case,
  spacing, `&` and a trailing ellipsis aside). Only when no item has that name do a
  leading "the" and a trailing "item", "option", "entry" or "command" count as wording,
  and then only one item may match. A missing or repeated name, a no, a block, a stop
  or a failure closes the menu (Collapse, then Escape if it is still open; nothing for
  a plain list, which was never opened) and chooses nothing. Submenus are refused:
  opening one is not a choice.
- A menu item that pastes, inserts, types or fills in is refused as
  `GestureStop::PasswordField` when the focused control, or for a context menu its
  control, is a password field or cannot be shown not to be one; so is a drop onto
  one. Both are read before the menu opens, and only for an item that puts text in.
  The focused control is UI Automation's focused element, read with the window in
  front (it is brought forward if another window is) and only when it belongs to the
  window's process; a window's focus handle is not used, since for WPF, Qt, Chromium
  and Electron it is the whole window.
- Synthesized input goes through `input::play`, which releases every key and mouse
  button still held when the steps end, the user stops, the deadline passes, the
  system refuses a step, or the code panics. A drag that ends early is cancelled
  first: Escape while the button is down (only while the window is in front), then the
  pointer goes back to where the drag started before the release. A release the system
  refuses is retried, reported as `GestureError::InputStuck`, and retried again before
  any later input, which is refused until it goes through. That retry comes before the
  check for keys and buttons the user holds, since a button Howl left down reads as
  held too. Presses and moves are sent
  only while the target window is in front; releases are always sent. Input is refused
  while the user holds a modifier or mouse button, and lands only where a hit test
  finds the target element itself (or its menu popup, for a menu item). A part drawn
  inside it with no action of its own (no Invoke, Toggle, SelectionItem,
  ExpandCollapse or Value) counts as the element, as a list item's text does; a
  control inside it with an action does not.
- The grammar wording is in `commands::gestures`. The instruction loop
  (`core::contract::Step::command`, and the CLI's resolver) tries it before the
  grammar, and runs a gesture through `gesture::run` with the loop's operator: its
  outline, questions and stop key, and the scope's `Scope::gestures` executor.

## Password fields

- `NativeExecutor` runs every element action through `safety::secret_field::PasswordGuard`
  with UI Automation `IsPassword` as the probe: setting or appending a value in a password
  field, or a field whose kind cannot be read, fails as `Unavailable`, and
  `take_password_refusal` says why. Value evidence is never prepared for a password field.
- A key press that types or pastes (`check_chord_into_focus`) into a focused password
  field, or a focused control whose kind cannot be read, fails as
  `DesktopError::PasswordField` before any key is sent.
- `UiReader::value` blanks a password field's value without reading it, for any table of
  controls shown to a planner or model.

## Not covered yet

Submenus and drags between windows are not covered yet. Opening a Start-menu
app by display name ("Calculator", "Visual Studio Code") or passing arguments are not
supported.
