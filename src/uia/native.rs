use super::contract::{
    Bounds, ChangeKind, Element, ElementRef, Role, Snapshot, TreeQuality, UiEvent, UiEvents,
    UiReader,
};
use crate::actions::{NativeExecutor, gesture::left_its_place};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf, Prefix},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_INVALIDARG, HWND, RECT},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize, SAFEARRAY,
            },
            Ole::{
                SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound,
                SafeArrayGetUBound,
            },
            Variant::{VARIANT, VT_ARRAY, VT_BOOL, VT_BSTR, VT_I4, VariantClear},
        },
        UI::{
            Accessibility::*,
            Controls::TOOLTIPS_CLASSW,
            WindowsAndMessaging::{
                GA_ROOT, GW_HWNDNEXT, GW_OWNER, GetAncestor, GetClassNameW, GetDlgItem,
                GetForegroundWindow, GetTopWindow, GetWindow, GetWindowRect, GetWindowTextW,
                GetWindowThreadProcessId, IDOK, IsWindow, IsWindowVisible,
            },
        },
    },
    core::{AgileReference, Error, Interface, Ref, Result, implement},
};

const MAX_ELEMENTS: i32 = 8_192;
static GENERATION: AtomicU64 = AtomicU64::new(1);
type RuntimeId = Vec<i32>;
type EventIndex = Arc<Mutex<HashMap<RuntimeId, ElementRef>>>;
type InputWatch = Arc<Mutex<Option<InputEvidence>>>;
const INVOKE_POLL: Duration = Duration::from_millis(50);

#[derive(Clone)]
struct InputEvidence {
    expected: UiEvent,
    value: Option<Arc<[u16]>>,
    send: SyncSender<()>,
}

/// A UI Automation reader scoped to one top-level window. Create and use it
/// on a non-UI thread initialized as MTA (or not yet initialized for COM).
pub struct NativeUi {
    shared: Rc<Session>,
}

pub struct NativeUiEvents {
    pending: Receiver<NativeEvent>,
    send: SyncSender<NativeEvent>,
    probes: Option<SyncSender<InvokeProbe>>,
    index: EventIndex,
    session: Rc<Session>,
}

pub(crate) struct Session {
    pub(crate) automation: IUIAutomation,
    root: IUIAutomationElement,
    pub(crate) window: HWND,
    cache: IUIAutomationCacheRequest,
    index: EventIndex,
    input: InputWatch,
    dialog_invoke: RefCell<Option<SaveAttempt>>,
    bound_owner: Option<(u32, u32)>,
    invoke_evidence: RefCell<Option<InvokeEvidence>>,
    elements: RefCell<(u64, Vec<IUIAutomationElement>)>,
    /// The window's text when it was last read, so a control that changes on its own
    /// before an action, such as a clock, is not taken as that action's effect.
    seen_text: RefCell<Option<WindowText>>,
    _apartment: Apartment,
}

struct SaveAttempt {
    expected: UiEvent,
    destinations: Vec<(PathBuf, Option<FileStamp>)>,
}

#[derive(PartialEq, Eq)]
struct FileStamp(u64, u64, u64);

fn file_stamp(path: &Path) -> std::io::Result<Option<FileStamp>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(FileStamp(
            metadata.creation_time(),
            metadata.last_write_time(),
            metadata.file_size(),
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
        Ok(_) => Err(std::io::ErrorKind::InvalidInput.into()),
    }
}

impl SaveAttempt {
    fn new(
        expected: UiEvent,
        path: Option<String>,
        folder: Option<PathBuf>,
        notepad: bool,
    ) -> Self {
        let destinations = path
            .map(PathBuf::from)
            .and_then(|path| local_save_destination(path, folder.as_deref()))
            .into_iter()
            .flat_map(|path| {
                let default =
                    (notepad && path.extension().is_none()).then(|| path.with_extension("txt"));
                std::iter::once(path).chain(default)
            })
            .filter_map(|path| {
                let before = file_stamp(&path).ok()?;
                Some((path, before))
            })
            .collect();
        Self {
            expected,
            destinations,
        }
    }

    fn verified_event(&self, dialog_open: bool) -> Option<UiEvent> {
        if dialog_open {
            return None;
        }
        self.destinations
            .iter()
            .any(|(path, before)| {
                file_stamp(path)
                    .ok()
                    .flatten()
                    .is_some_and(|after| before.as_ref() != Some(&after))
            })
            .then_some(self.expected)
    }
}

fn local_save_destination(path: PathBuf, folder: Option<&Path>) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path
    } else if matches!(path.components().next(), Some(Component::Normal(_)))
        && path.components().count() == 1
    {
        folder?.join(path)
    } else {
        return None;
    };
    (path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))
        ))
    .then_some(path)
}

pub(crate) struct InvokeEvidence {
    element: Option<AgileReference<IUIAutomationElement>>,
    before: Arc<InvokeState>,
    cancelled: Arc<AtomicBool>,
    event: UiEvent,
    /// For a typed value: what the control must read back as.
    wanted: Option<Arc<[u16]>>,
}

impl Drop for InvokeEvidence {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

enum NativeEvent {
    Uia(UiEvent),
    InvokeChanged(Arc<InvokeState>),
}

struct InvokeProbe {
    element: AgileReference<IUIAutomationElement>,
    window: isize,
    owner: (u32, u32),
    before: Arc<InvokeState>,
    wanted: Option<Arc<[u16]>>,
    cancelled: Arc<AtomicBool>,
    started: Instant,
    timeout: Duration,
}

impl InvokeProbe {
    fn sample(self, send: &SyncSender<NativeEvent>, reader: Option<&TextReader>) {
        let active =
            || self.started.elapsed() < self.timeout && !self.cancelled.load(Ordering::Relaxed);
        let window = HWND(self.window as _);
        if let Some(wanted) = &self.wanted {
            let Ok(element) = self.element.resolve() else {
                return;
            };
            while active() && window_owner(window) == Some(self.owner) {
                if current_value(&element).as_deref() == Some(&wanted[..]) && active() {
                    let _ = send.try_send(NativeEvent::InvokeChanged(self.before));
                    return;
                }
                thread::sleep(INVOKE_POLL.min(self.timeout.saturating_sub(self.started.elapsed())));
            }
            return;
        }
        let mut reference = Some(self.element);
        let mut element = None;
        while active() {
            if window_owner(window) != Some(self.owner) {
                return;
            }
            let mut after = InvokeState {
                caption: window_caption(window),
                ..InvokeState::default()
            };
            if active() && !self.before.changed_to(&after) {
                if let Some(reference) = reference.take() {
                    element = reference.resolve().ok();
                }
                if let Some(element) = &element
                    && let Some(control) = invoke_control_state(self.owner.1, element, active)
                {
                    after.name = control.name;
                    after.enabled = control.enabled;
                }
            }
            if active()
                && self.before.text.is_some()
                && !self.before.changed_to(&after)
                && let Some(reader) = reader
            {
                after.text = reader.read(window);
            }
            if self.before.changed_to(&after)
                && active()
                && window_owner(window) == Some(self.owner)
            {
                let _ = send.try_send(NativeEvent::InvokeChanged(self.before));
                return;
            }
            thread::sleep(INVOKE_POLL.min(self.timeout.saturating_sub(self.started.elapsed())));
        }
    }
}

fn start_invoke_worker(send: SyncSender<NativeEvent>) -> Option<SyncSender<InvokeProbe>> {
    let (requests, pending) = mpsc::sync_channel::<InvokeProbe>(1);
    thread::Builder::new()
        .spawn(move || {
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .is_err()
            {
                return;
            }
            let _apartment = Apartment;
            let reader = TextReader::new().ok();
            while let Ok(probe) = pending.recv() {
                probe.sample(&send, reader.as_ref());
            }
        })
        .ok()?;
    Some(requests)
}

#[derive(Default)]
struct InvokeState {
    caption: Option<Vec<u16>>,
    name: Option<Vec<u16>>,
    enabled: Option<bool>,
    /// The text of every control in the window, so a click whose only effect is new
    /// text elsewhere in that window, such as a status line, still counts.
    text: Option<WindowText>,
    /// Controls whose text changed on its own between the last reading of the window
    /// and the action. A later change in them proves nothing about the action.
    moving: Vec<bool>,
}

type WindowText = Vec<Vec<u16>>;

/// Reads the text of a window's controls on whichever thread owns it.
struct TextReader {
    automation: IUIAutomation,
}

impl TextReader {
    fn new() -> Result<Self> {
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)? };
        let timeouts = automation.cast::<IUIAutomation2>()?;
        unsafe {
            timeouts.SetConnectionTimeout(500)?;
            timeouts.SetTransactionTimeout(500)?;
        }
        Ok(Self { automation })
    }

    fn read(&self, window: HWND) -> Option<WindowText> {
        let root = unsafe { self.automation.ElementFromHandle(window) }.ok()?;
        window_text(&self.automation, &root)
    }
}

/// The name of every control in the window, and the window text of each control that
/// has its own window handle, because a label given an accessible name keeps its shown
/// text out of its name. None when the window is too large or did not answer in full:
/// half a reading must never look like a change.
fn window_text(automation: &IUIAutomation, root: &IUIAutomationElement) -> Option<WindowText> {
    let cache = unsafe { automation.CreateCacheRequest() }.ok()?;
    unsafe {
        cache.AddProperty(UIA_NamePropertyId).ok()?;
        cache.AddProperty(UIA_NativeWindowHandlePropertyId).ok()?;
    }
    let condition = unsafe { automation.ControlViewCondition() }.ok()?;
    let list = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &condition, &cache) }.ok()?;
    let count = unsafe { list.Length() }.ok()?;
    if count > MAX_ELEMENTS {
        return None;
    }
    (0..count)
        .map(|i| element_text(&unsafe { list.GetElement(i) }.ok()?))
        .collect()
}

/// One control's cached name, then the text of its own window if it has one.
fn element_text(element: &IUIAutomationElement) -> Option<Vec<u16>> {
    let mut text = unsafe { element.CachedName() }.ok()?.to_vec();
    text.push(0);
    let handle = unsafe { element.CachedNativeWindowHandle() }.ok()?;
    if !handle.is_invalid()
        && let Some(shown) = window_caption(handle)
    {
        text.extend_from_slice(&shown);
    }
    Some(text)
}

impl InvokeState {
    fn changed_to(&self, after: &Self) -> bool {
        fn changed<T: PartialEq>(before: &Option<T>, after: &Option<T>) -> bool {
            matches!((before, after), (Some(before), Some(after)) if before != after)
        }
        let text_changed = match (&self.text, &after.text) {
            (Some(before), Some(after)) if before.len() == after.len() => before
                .iter()
                .zip(after)
                .zip(&self.moving)
                .any(|((before, after), moving)| !moving && before != after),
            (Some(_), Some(_)) => true,
            _ => false,
        };
        changed(&self.caption, &after.caption)
            || changed(&self.name, &after.name)
            || changed(&self.enabled, &after.enabled)
            || text_changed
    }

    /// Keep the window's text as the baseline only when it can be compared with an
    /// earlier reading of the same controls, and mark the ones that changed meanwhile.
    fn with_text(mut self, earlier: Option<WindowText>, now: Option<WindowText>) -> Self {
        if let (Some(earlier), Some(now)) = (earlier, now)
            && earlier.len() == now.len()
        {
            self.moving = earlier.iter().zip(&now).map(|(a, b)| a != b).collect();
            self.text = Some(now);
        }
        self
    }
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            let _ = self.automation.RemoveAllEventHandlers();
        }
    }
}

impl NativeUi {
    pub(crate) fn window(&self) -> HWND {
        self.shared.window
    }

    /// UI Automation's runtime id of an element of the latest snapshot. It names the
    /// same control in every snapshot while the control exists.
    pub fn runtime_id(&self, reference: ElementRef) -> Option<Vec<i32>> {
        self.shared.identity(reference)
    }

    /// `IsPassword` of an element of the latest snapshot; `None` when unreadable.
    pub fn is_password(&self, reference: ElementRef) -> Option<bool> {
        crate::safety::windows::is_password_field(&self.shared.element(reference)?)
    }

    /// `IsPassword` of the control with keyboard focus in this window; `None` when
    /// unreadable, or when the focus may be in another window.
    pub fn focused_is_password(&self) -> Option<bool> {
        let session = &self.shared;
        let focused = unsafe { session.automation.GetFocusedElement() }.ok()?;
        let in_front = unsafe { GetForegroundWindow() } == session.window;
        let process = unsafe { focused.CurrentProcessId() }
            .ok()
            .and_then(|process| u32::try_from(process).ok());
        super::focus_in_window(in_front, process, session.process_id(), || {
            crate::safety::windows::is_password_field(&focused)
        })
    }

    /// See [`Self::text_state`], for the control with keyboard focus when it is in this
    /// window's process.
    pub fn focused_text_state(&self) -> Option<u64> {
        let focused = unsafe { self.shared.automation.GetFocusedElement() }.ok()?;
        let process = unsafe { focused.CurrentProcessId() }.ok()? as u32;
        (Some(process) == self.shared.process_id()).then_some(())?;
        text_state(&focused)
    }

    /// A fingerprint of a text control's text and selection, so a key press that only
    /// selects or deletes text, such as Ctrl+A or Delete in an editor, can be seen to
    /// change it. Neither text is kept. `None` for a password field or a control
    /// without text.
    pub fn text_state(&self, reference: ElementRef) -> Option<u64> {
        text_state(&self.shared.element(reference)?)
    }

    /// Bind the reader, events and executor to the foreground window at open.
    pub fn foreground() -> Result<(Self, NativeUiEvents, NativeExecutor)> {
        Self::for_window(unsafe { GetForegroundWindow() })
    }

    /// Bind to the first visible top-level window owned by this PID, ignoring tooltips.
    pub fn for_process(process_id: u32) -> Result<(Self, NativeUiEvents, NativeExecutor)> {
        let window = window_for_process(process_id)?;
        let owner = window_owner(window)
            .filter(|&(_, pid)| pid == process_id)
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        Self::attach(window, Some(owner))
    }

    /// Bind to one top-level window and to the process that owns it now, so a later
    /// change in that window can count as evidence that a click took effect.
    pub fn for_window(window: HWND) -> Result<(Self, NativeUiEvents, NativeExecutor)> {
        Self::attach(window, window_owner(window))
    }

    fn attach(
        window: HWND,
        bound_owner: Option<(u32, u32)>,
    ) -> Result<(Self, NativeUiEvents, NativeExecutor)> {
        if window.is_invalid() || unsafe { GetAncestor(window, GA_ROOT) } != window {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        let apartment = Apartment;
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)? };
        let automation2 = automation.cast::<IUIAutomation2>()?;
        unsafe {
            automation2.SetConnectionTimeout(500)?;
            automation2.SetTransactionTimeout(500)?;
            // UI Automation pattern methods, Invoke and ValuePattern.SetValue among
            // them, set the focus by default. Only Howl's foreground calls may take
            // it, so the session starts with it off and those calls turn it on for
            // their length (see `ForegroundFocus`).
            automation2.SetAutoSetFocus(false)?;
        }
        let root = unsafe { automation.ElementFromHandle(window)? };
        let index = EventIndex::default();
        let cache = unsafe { automation.CreateCacheRequest()? };
        unsafe {
            cache.AddProperty(UIA_RuntimeIdPropertyId)?;
            cache.AddProperty(UIA_NamePropertyId)?;
            cache.AddProperty(UIA_ControlTypePropertyId)?;
            cache.AddProperty(UIA_IsValuePatternAvailablePropertyId)?;
            cache.AddProperty(UIA_ValueIsReadOnlyPropertyId)?;
            cache.AddProperty(UIA_NativeWindowHandlePropertyId)?;
        }
        let shared = Rc::new(Session {
            automation,
            root,
            window,
            cache,
            index: index.clone(),
            input: InputWatch::default(),
            dialog_invoke: RefCell::default(),
            bound_owner,
            invoke_evidence: RefCell::default(),
            elements: RefCell::default(),
            seen_text: RefCell::default(),
            _apartment: apartment,
        });
        let (send, pending) = mpsc::sync_channel(512);
        shared.subscribe(Events {
            send: send.clone(),
            index: index.clone(),
            input: shared.input.clone(),
        })?;
        Ok((
            Self {
                shared: shared.clone(),
            },
            NativeUiEvents {
                pending,
                send,
                probes: None,
                index,
                session: shared.clone(),
            },
            NativeExecutor::new(shared),
        ))
    }
}

/// UI Automation's automatic focus for pattern methods: on for one foreground
/// call and off again when it ends, error or not.
pub(crate) struct ForegroundFocus {
    automation: IUIAutomation2,
}

impl Session {
    /// Turns focus-following on for a foreground call and returns the guard that
    /// turns it back off; `None` when UI Automation cannot be told, which leaves
    /// the call as a background one, with no panic.
    pub(crate) fn foreground_focus(&self) -> Option<ForegroundFocus> {
        let automation = self.automation.cast::<IUIAutomation2>().ok()?;
        unsafe { automation.SetAutoSetFocus(true) }.ok()?;
        Some(ForegroundFocus { automation })
    }
}

impl Drop for ForegroundFocus {
    fn drop(&mut self) {
        let _ = unsafe { self.automation.SetAutoSetFocus(false) };
    }
}

fn window_for_process(process_id: u32) -> Result<HWND> {
    let mut candidate = unsafe { GetTopWindow(None) };
    while let Ok(window) = candidate {
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        if owner == process_id
            && unsafe { IsWindowVisible(window) }.as_bool()
            && !is_tooltip(window)
        {
            return Ok(window);
        }
        candidate = unsafe { GetWindow(window, GW_HWNDNEXT) };
    }
    Err(Error::from_hresult(E_FAIL))
}

fn is_tooltip(window: HWND) -> bool {
    let mut class = [0; 32];
    let length = unsafe { GetClassNameW(window, &mut class) } as usize;
    class.get(..length) == Some(unsafe { TOOLTIPS_CLASSW.as_wide() })
}

#[cfg(test)]
#[test]
fn pid_binding_ignores_visible_topmost_tooltips() -> Result<()> {
    use windows::Win32::UI::{
        Controls::InitCommonControls,
        WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_TOPMOST, SWP_NOACTIVATE, SetWindowPos,
            WINDOW_EX_STYLE, WS_POPUP, WS_VISIBLE,
        },
    };
    use windows::core::w;

    unsafe {
        InitCommonControls();
        let create = |class, owner| {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!(""),
                WS_POPUP | WS_VISIBLE,
                20,
                20,
                120,
                24,
                owner,
                None,
                None,
                None,
            )
        };
        let main = create(w!("STATIC"), None)?;
        let tooltip = create(TOOLTIPS_CLASSW, Some(main))?;
        SetWindowPos(tooltip, Some(HWND_TOPMOST), 20, 20, 120, 24, SWP_NOACTIVATE)?;
        assert!(IsWindowVisible(tooltip).as_bool());
        let selected = window_for_process(std::process::id());
        DestroyWindow(tooltip)?;
        DestroyWindow(main)?;
        assert_eq!(selected?, main);
    }
    Ok(())
}

const AUTOMATION_EVENTS: [UIA_EVENT_ID; 4] = [
    UIA_Invoke_InvokedEventId,
    UIA_SelectionItem_ElementSelectedEventId,
    UIA_SelectionItem_ElementAddedToSelectionEventId,
    UIA_Text_TextChangedEventId,
];
const PROPERTIES: [UIA_PROPERTY_ID; 5] = [
    UIA_ValueValuePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
    UIA_ScrollVerticalScrollPercentPropertyId,
    UIA_ScrollHorizontalScrollPercentPropertyId,
];

/// The file-name box of a common file dialog: the edit with control id 1001.
pub(crate) fn is_filename_edit(element: &IUIAutomationElement) -> bool {
    unsafe { element.CurrentControlType() }.ok() == Some(UIA_EditControlTypeId)
        && unsafe { element.CurrentAutomationId() }.is_ok_and(|id| id == "1001")
        && unsafe { element.CurrentName() }
            .is_ok_and(|name| crate::commands::same_name(&name.to_string(), "File name"))
}

impl Session {
    pub(crate) fn save_dialog_button(&self) -> Option<HWND> {
        let dialog = self.window;
        unsafe {
            let mut name = [0; 16];
            let len = GetWindowTextW(dialog, &mut name);
            if len <= 0
                || !crate::commands::same_name(
                    &String::from_utf16_lossy(&name[..len as usize]),
                    "Save As",
                )
                || GetWindow(dialog, GW_OWNER).is_err()
            {
                return None;
            }
            let len = GetClassNameW(dialog, &mut name);
            if len <= 0 || String::from_utf16_lossy(&name[..len as usize]) != "#32770" {
                return None;
            }
            GetDlgItem(Some(dialog), IDOK.0).ok()
        }
    }

    pub(crate) fn watch_dialog_invoke(
        &self,
        expected: UiEvent,
        path: Option<String>,
        folder: Option<PathBuf>,
        notepad: bool,
    ) {
        self.dialog_invoke
            .replace(Some(SaveAttempt::new(expected, path, folder, notepad)));
    }

    pub(crate) fn prepare_invoke_evidence(
        &self,
        element: &IUIAutomationElement,
        event: UiEvent,
    ) -> Option<InvokeEvidence> {
        self.invoke_evidence.borrow_mut().take();
        let owner = self.bound_owner?;
        if window_owner(self.window) != Some(owner) {
            return None;
        }
        let mut before = invoke_control_state(owner.1, element, || true)?.with_text(
            self.seen_text.take(),
            window_text(&self.automation, &self.root),
        );
        before.caption = window_caption(self.window);
        if window_owner(self.window) != Some(owner) {
            return None;
        }
        Some(InvokeEvidence {
            before: Arc::new(before),
            element: Some(AgileReference::new(element).ok()?),
            cancelled: Arc::default(),
            event,
            wanted: None,
        })
    }

    /// Evidence for a typed value that does not depend on the app raising an event:
    /// the control did not hold the text before, and reads back as exactly that text
    /// afterwards.
    pub(crate) fn prepare_value_evidence(
        &self,
        element: &IUIAutomationElement,
        event: UiEvent,
        wanted: &str,
    ) -> Option<InvokeEvidence> {
        self.invoke_evidence.borrow_mut().take();
        let owner = self.bound_owner?;
        if window_owner(self.window) != Some(owner)
            || unsafe { element.CurrentProcessId() }.ok()? as u32 != owner.1
            || unsafe { element.CurrentIsPassword() }.map_or(true, |password| password.as_bool())
        {
            return None;
        }
        let wanted: Arc<[u16]> = wanted.encode_utf16().collect();
        if current_value(element)?[..] == wanted[..] {
            return None;
        }
        Some(InvokeEvidence {
            before: Arc::default(),
            element: Some(AgileReference::new(element).ok()?),
            cancelled: Arc::default(),
            event,
            wanted: Some(wanted),
        })
    }

    pub(crate) fn watch_invoke(&self, evidence: InvokeEvidence) {
        *self.invoke_evidence.borrow_mut() = Some(evidence);
    }

    pub(crate) fn watch_input(&self, expected: UiEvent, value: Option<Vec<u16>>) -> Receiver<()> {
        let (send, receive) = mpsc::sync_channel(1);
        *self.input.lock().unwrap() = Some(InputEvidence {
            expected,
            value: value.map(Arc::from),
            send,
        });
        receive
    }

    pub(crate) fn stop_watching_input(&self) {
        self.input.lock().unwrap().take();
    }

    fn subscribe(&self, events: Events) -> Result<()> {
        let event_cache = unsafe { self.automation.CreateCacheRequest()? };
        unsafe {
            event_cache.AddProperty(UIA_RuntimeIdPropertyId)?;
            event_cache.AddProperty(UIA_ValueValuePropertyId)?;
        }
        let invoke: IUIAutomationEventHandler = events.into();
        let property = invoke.cast::<IUIAutomationPropertyChangedEventHandler>()?;
        let focus = invoke.cast::<IUIAutomationFocusChangedEventHandler>()?;
        unsafe {
            for event in AUTOMATION_EVENTS {
                self.automation.AddAutomationEventHandler(
                    event,
                    &self.root,
                    TreeScope_Subtree,
                    &event_cache,
                    &invoke,
                )?;
            }
            self.automation.AddPropertyChangedEventHandlerNativeArray(
                &self.root,
                TreeScope_Subtree,
                &event_cache,
                &property,
                &PROPERTIES,
            )?;
            self.automation
                .AddFocusChangedEventHandler(&event_cache, &focus)?;
        }
        Ok(())
    }

    pub(crate) fn element(&self, reference: ElementRef) -> Option<IUIAutomationElement> {
        let elements = self.elements.borrow();
        if elements.0 != reference.snapshot {
            return None;
        }
        elements.1.get(usize::try_from(reference.id).ok()?).cloned()
    }

    pub(crate) fn find_element(
        &self,
        mut predicate: impl FnMut(&IUIAutomationElement) -> bool,
    ) -> Option<IUIAutomationElement> {
        self.elements
            .borrow()
            .1
            .iter()
            .find(|element| predicate(element))
            .cloned()
    }

    fn read(&self, version: u64) -> Result<Snapshot> {
        let condition = unsafe { self.automation.ControlViewCondition()? };
        let list = unsafe {
            self.root
                .FindAllBuildCache(TreeScope_Subtree, &condition, &self.cache)?
        };
        let count = unsafe { list.Length()? };
        let mut quality = if count > MAX_ELEMENTS {
            TreeQuality::Partial
        } else {
            TreeQuality::Usable
        };
        let mut elements = Vec::new();
        let mut handles = Vec::new();
        let mut index = HashMap::new();
        let save_dialog = self.save_dialog_button().is_some();
        let mut text = (count <= MAX_ELEMENTS).then(Vec::new);
        for i in 0..count.min(MAX_ELEMENTS) {
            let result = unsafe { list.GetElement(i) }.and_then(|handle| {
                Ok((
                    cached_runtime_id(&handle)?,
                    unsafe { handle.CachedControlType()? },
                    unsafe { handle.CachedName()? },
                    handle,
                ))
            });
            let Ok((runtime_id, control, name, handle)) = result else {
                quality = TreeQuality::Partial;
                text = None;
                continue;
            };
            text = text.and_then(|mut text| {
                text.push(element_text(&handle)?);
                Some(text)
            });
            if index.contains_key(&runtime_id) {
                continue;
            }
            let reference = ElementRef {
                snapshot: version,
                id: handles.len() as u64,
            };
            #[allow(non_upper_case_globals)]
            let role = match control {
                UIA_ButtonControlTypeId => Role::Button,
                UIA_EditControlTypeId | UIA_DocumentControlTypeId => Role::Edit,
                // Save As exposes the filename as both a combo and its inner Edit.
                UIA_ComboBoxControlTypeId
                    if !(save_dialog
                        && crate::commands::same_name(&name.to_string(), "File name"))
                        && is_editable_combo(&handle) =>
                {
                    Role::Edit
                }
                UIA_CheckBoxControlTypeId => Role::Checkbox,
                _ => Role::Other,
            };
            elements.push(Element {
                reference,
                role,
                name: name.to_string(),
            });
            handles.push(handle);
            index.insert(runtime_id, reference);
        }
        *self.elements.borrow_mut() = (version, handles);
        *self.index.lock().unwrap() = index;
        *self.seen_text.borrow_mut() = text;
        if elements.is_empty() {
            quality = if count > 0 {
                TreeQuality::Partial
            } else {
                TreeQuality::Unavailable
            };
        }
        Ok(Snapshot {
            version,
            quality,
            elements,
        })
    }
}

/// What the gesture effect checks compare before and after an action: the window's title
/// and text, the visible windows of its process, and the foreground window.
#[derive(Default)]
pub(crate) struct Observation {
    caption: Option<Vec<u16>>,
    windows: Vec<isize>,
    foreground: isize,
    text: Option<WindowText>,
    /// Text that changed on its own between the last snapshot and this reading.
    moving: Vec<bool>,
}

impl Observation {
    /// Take the foreground from a later reading: Howl brought the window forward to
    /// act, which is not the action's effect.
    pub(crate) fn take_foreground(&mut self, now: &Self) {
        self.foreground = now.foreground;
    }

    pub(crate) fn changed_to(&self, after: &Self) -> bool {
        let caption = matches!(
            (&self.caption, &after.caption),
            (Some(before), Some(after)) if before != after
        );
        let text = match (&self.text, &after.text) {
            (Some(before), Some(after)) if before.len() == after.len() => before
                .iter()
                .zip(after)
                .enumerate()
                .any(|(i, (before, after))| {
                    !self.moving.get(i).copied().unwrap_or(false) && before != after
                }),
            (Some(_), Some(_)) => true,
            _ => false,
        };
        caption || text || self.windows != after.windows || self.foreground != after.foreground
    }
}

/// Where a dragged item was before the drop: its container's items by runtime id, and
/// how many controls named like it the drop target held.
pub(crate) struct Place {
    container: IUIAutomationElement,
    item: RuntimeId,
    target: RuntimeId,
    items: Vec<RuntimeId>,
    destination: IUIAutomationElement,
    name: windows::core::BSTR,
    copies: Option<i32>,
}

impl Session {
    /// Read where `item` is before it is dragged onto `destination`. `None` when its
    /// container or its items cannot be read, so the drop cannot be shown to work.
    pub(crate) fn place_of(
        &self,
        item: &IUIAutomationElement,
        destination: &IUIAutomationElement,
    ) -> Option<Place> {
        let walker = unsafe { self.automation.ControlViewWalker() }.ok()?;
        let container = unsafe { walker.GetParentElement(item) }.ok()?;
        let items = self.item_ids(&container)?;
        let name = unsafe { item.CurrentName() }.ok()?;
        Some(Place {
            item: current_runtime_id(item)?,
            target: current_runtime_id(destination)?,
            items,
            copies: self.named_within(destination, &name),
            container,
            destination: destination.clone(),
            name,
        })
    }

    /// Whether the drop took effect on the dragged item itself: it left its container or
    /// moved next to the drop target (see [`left_its_place`]), or, for a drop that
    /// copies, the drop target now holds one more control named like it. Nothing else in
    /// the window counts: not its title, its text, a clock, or a window opening.
    pub(crate) fn dropped(&self, place: &Place) -> bool {
        let moved = self
            .item_ids(&place.container)
            .is_some_and(|now| left_its_place(&place.items, &now, &place.item, &place.target));
        let copied = matches!(
            (place.copies, self.named_within(&place.destination, &place.name)),
            (Some(before), Some(now)) if now > before
        );
        moved || copied
    }

    /// The runtime ids of `container`'s items in the control view, in order.
    fn item_ids(&self, container: &IUIAutomationElement) -> Option<Vec<RuntimeId>> {
        let cache = unsafe { self.automation.CreateCacheRequest() }.ok()?;
        unsafe { cache.AddProperty(UIA_RuntimeIdPropertyId) }.ok()?;
        let condition = unsafe { self.automation.ControlViewCondition() }.ok()?;
        let list =
            unsafe { container.FindAllBuildCache(TreeScope_Children, &condition, &cache) }.ok()?;
        let count = unsafe { list.Length() }.ok()?;
        if count > MAX_ELEMENTS {
            return None;
        }
        (0..count)
            .map(|i| cached_runtime_id(&unsafe { list.GetElement(i) }.ok()?).ok())
            .collect()
    }

    /// How many controls inside `element` are named `name`.
    fn named_within(
        &self,
        element: &IUIAutomationElement,
        name: &windows::core::BSTR,
    ) -> Option<i32> {
        let condition = unsafe {
            self.automation
                .CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(name.clone()))
        }
        .ok()?;
        let list = unsafe { element.FindAll(TreeScope_Descendants, &condition) }.ok()?;
        unsafe { list.Length() }.ok()
    }
}

impl Session {
    /// Where an element of the latest snapshot is on screen, clipped to its window, or
    /// `None` when none of it is inside the window. With `popup`, for the items of an open
    /// menu, whose popup lies outside the window, the element's own rectangle counts.
    pub(crate) fn bounds(&self, element: ElementRef, popup: bool) -> Option<Bounds> {
        let handle = self.element(element)?;
        if unsafe { handle.CurrentIsOffscreen() }.ok()?.as_bool() {
            return None;
        }
        let rect = unsafe { handle.CurrentBoundingRectangle() }.ok()?;
        let mut window = RECT::default();
        unsafe { GetWindowRect(self.window, &mut window) }.ok()?;
        visible_bounds(rect, window).or_else(|| {
            (popup && rect.left < rect.right && rect.top < rect.bottom).then_some(Bounds {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            })
        })
    }

    pub(crate) fn process_id(&self) -> Option<u32> {
        self.bound_owner
            .or_else(|| window_owner(self.window))
            .map(|(_, pid)| pid)
    }

    /// A reading to compare later ones with. Text that changed since the last snapshot
    /// is marked as moving on its own, so it is not taken as an effect.
    pub(crate) fn observe_before(&self) -> Observation {
        let mut before = self.observe();
        let earlier = self.seen_text.borrow();
        if let (Some(earlier), Some(now)) = (earlier.as_ref(), before.text.as_ref())
            && earlier.len() == now.len()
        {
            before.moving = earlier.iter().zip(now).map(|(a, b)| a != b).collect();
        }
        before
    }

    pub(crate) fn observe(&self) -> Observation {
        Observation {
            caption: window_caption(self.window),
            windows: self.process_id().map(process_windows).unwrap_or_default(),
            foreground: unsafe { GetForegroundWindow() }.0 as isize,
            text: window_text(&self.automation, &self.root),
            moving: Vec::new(),
        }
    }

    /// The items of an open menu or drop-down list of this window's process, with their
    /// names (accelerator text after a tab dropped): visible items of a menu inside the
    /// window (a Win32 menu bar's drop-down) or of a top-level popup menu. With an opener,
    /// its own menu or list items count too, including hidden ones when \`hidden\` is set.
    pub(crate) fn menu_items(
        &self,
        opener: Option<&IUIAutomationElement>,
        hidden: bool,
    ) -> Vec<(IUIAutomationElement, String)> {
        let mut found: Vec<IUIAutomationElement> = Vec::new();
        let mut add = |list: Result<IUIAutomationElementArray>, hidden: bool| {
            let Ok(list) = list else {
                return;
            };
            let count = unsafe { list.Length() }.unwrap_or(0).min(MAX_MENU_ITEMS);
            for i in 0..count {
                let Ok(item) = (unsafe { list.GetElement(i) }) else {
                    continue;
                };
                let shown = !unsafe { item.CurrentIsOffscreen() }
                    .map(|offscreen| offscreen.as_bool())
                    .unwrap_or(true);
                if (hidden || shown)
                    && !found.iter().any(|known| {
                        unsafe { self.automation.CompareElements(known, &item) }
                            .is_ok_and(|same| same.as_bool())
                    })
                {
                    found.push(item);
                }
            }
        };
        let control = |id: UIA_CONTROLTYPE_ID| unsafe {
            self.automation
                .CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(id.0))
        };
        let (Ok(menu_item), Ok(list_item), Ok(menu)) = (
            control(UIA_MenuItemControlTypeId),
            control(UIA_ListItemControlTypeId),
            control(UIA_MenuControlTypeId),
        ) else {
            return Vec::new();
        };
        if let Some(opener) = opener
            && let Ok(items) = unsafe { self.automation.CreateOrCondition(&menu_item, &list_item) }
        {
            add(
                unsafe { opener.FindAll(TreeScope_Descendants, &items) },
                hidden,
            );
        }
        if let Ok(menus) = unsafe { self.root.FindAll(TreeScope_Descendants, &menu) } {
            let count = unsafe { menus.Length() }.unwrap_or(0).min(MAX_MENU_ITEMS);
            for i in 0..count {
                if let Ok(popup) = unsafe { menus.GetElement(i) } {
                    add(
                        unsafe { popup.FindAll(TreeScope_Children, &menu_item) },
                        false,
                    );
                }
            }
        }
        if let Some(pid) = self.process_id()
            && let Ok(process) = unsafe {
                self.automation
                    .CreatePropertyCondition(UIA_ProcessIdPropertyId, &VARIANT::from(pid as i32))
            }
            && let Ok(popups) = unsafe { self.automation.CreateAndCondition(&process, &menu) }
            && let Ok(desktop) = unsafe { self.automation.GetRootElement() }
            && let Ok(menus) = unsafe { desktop.FindAll(TreeScope_Children, &popups) }
        {
            let count = unsafe { menus.Length() }.unwrap_or(0).min(MAX_MENU_ITEMS);
            for i in 0..count {
                if let Ok(popup) = unsafe { menus.GetElement(i) } {
                    add(
                        unsafe { popup.FindAll(TreeScope_Children, &menu_item) },
                        false,
                    );
                }
            }
        }
        found
            .into_iter()
            .filter_map(|item| {
                let name = unsafe { item.CurrentName() }.ok()?.to_string();
                let name = name
                    .split('\t')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                Some((item, name))
            })
            .collect()
    }

    /// Make an open menu's items the current snapshot, so actions can name them.
    pub(crate) fn adopt_items(&self, items: Vec<(IUIAutomationElement, String)>) -> Snapshot {
        let version = GENERATION.fetch_add(1, Ordering::Relaxed);
        self.index.lock().unwrap().clear();
        let elements = items
            .iter()
            .enumerate()
            .map(|(id, (_, name))| Element {
                reference: ElementRef {
                    snapshot: version,
                    id: id as u64,
                },
                role: Role::Other,
                name: name.clone(),
            })
            .collect();
        *self.elements.borrow_mut() = (version, items.into_iter().map(|(item, _)| item).collect());
        *self.seen_text.borrow_mut() = None;
        Snapshot {
            version,
            quality: TreeQuality::Usable,
            elements,
        }
    }
}

const MAX_MENU_ITEMS: i32 = 512;

/// Reads which control has keyboard focus, on whatever thread it was made on.
pub(crate) struct FocusReader {
    automation: IUIAutomation,
    _apartment: Option<Apartment>,
}

impl FocusReader {
    pub(crate) fn new() -> Option<Self> {
        let apartment = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .is_ok()
            .then_some(Apartment);
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }.ok()?;
        let timeouts = automation.cast::<IUIAutomation2>().ok()?;
        unsafe {
            timeouts.SetConnectionTimeout(200).ok()?;
            timeouts.SetTransactionTimeout(200).ok()?;
        }
        Some(Self {
            automation,
            _apartment: apartment,
        })
    }

    pub(crate) fn focused(&self) -> Option<IUIAutomationElement> {
        unsafe { self.automation.GetFocusedElement() }.ok()
    }
}

/// Text read for [`NativeUi::text_state`], at most.
const TEXT_STATE_CHARS: i32 = 1 << 20;

fn text_state(element: &IUIAutomationElement) -> Option<u64> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    if crate::safety::windows::is_password_field(element) != Some(false) {
        return None;
    }
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
            .ok()?;
    let mut hasher = DefaultHasher::new();
    unsafe { pattern.DocumentRange().ok()?.GetText(TEXT_STATE_CHARS) }
        .ok()?
        .to_string()
        .hash(&mut hasher);
    let selection = unsafe { pattern.GetSelection() }.ok()?;
    for i in 0..unsafe { selection.Length() }.ok()? {
        unsafe { selection.GetElement(i).ok()?.GetText(TEXT_STATE_CHARS) }
            .ok()?
            .to_string()
            .hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// The visible top-level windows of a process, tooltips excluded, in z-order.
fn process_windows(pid: u32) -> Vec<isize> {
    let mut windows = Vec::new();
    let mut candidate = unsafe { GetTopWindow(None) };
    while let Ok(window) = candidate {
        if window_owner(window).is_some_and(|(_, owner)| owner == pid)
            && unsafe { IsWindowVisible(window) }.as_bool()
            && !is_tooltip(window)
        {
            windows.push(window.0 as isize);
        }
        candidate = unsafe { GetWindow(window, GW_HWNDNEXT) };
    }
    windows.sort_unstable();
    windows
}

impl Session {
    /// The window's controls, read now: a new version, with the session's element
    /// list replaced by it, as every reader of this window shares it.
    pub(crate) fn snapshot(&self) -> Snapshot {
        let version = GENERATION.fetch_add(1, Ordering::Relaxed);
        *self.elements.borrow_mut() = (version, Vec::new());
        self.index.lock().unwrap().clear();
        self.read(version).unwrap_or(Snapshot {
            version,
            quality: TreeQuality::Unavailable,
            elements: Vec::new(),
        })
    }

    /// The identity of a control of the latest snapshot, as UI Automation gives it.
    pub(crate) fn identity(&self, element: ElementRef) -> Option<Vec<i32>> {
        cached_runtime_id(&self.element(element)?).ok()
    }
}

impl UiReader for NativeUi {
    fn snapshot(&mut self) -> Snapshot {
        self.shared.snapshot()
    }

    fn bounds(&mut self, element: ElementRef) -> Option<Bounds> {
        self.shared.bounds(element, false)
    }

    fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
        self.runtime_id(element)
    }

    fn value(&mut self, element: ElementRef) -> Option<String> {
        let handle = self.shared.element(element)?;
        let is_password = unsafe { handle.CurrentIsPassword() }
            .ok()
            .map(|password| password.as_bool());
        let text = super::shown_value(is_password, || unsafe {
            match handle.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                Ok(pattern) => Some(pattern.CurrentValue().ok()?.to_string()),
                Err(_) => Some(
                    handle
                        .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                        .ok()?
                        .DocumentRange()
                        .ok()?
                        .GetText(-1)
                        .ok()?
                        .to_string(),
                ),
            }
        })?;
        // A rich edit document always ends in a paragraph mark, even when empty.
        Some(text.strip_suffix('\r').unwrap_or(&text).to_owned())
    }

    fn focus_is_password(&mut self) -> Option<bool> {
        self.focused_is_password()
    }

    fn is_save_file_name(&mut self, element: ElementRef) -> bool {
        self.shared.save_dialog_button().is_some()
            && self
                .shared
                .element(element)
                .is_some_and(|handle| is_filename_edit(&handle))
    }
}

/// The part of an element's rectangle that lies inside its top-level window.
fn visible_bounds(element: RECT, window: RECT) -> Option<Bounds> {
    let bounds = Bounds {
        left: element.left.max(window.left),
        top: element.top.max(window.top),
        right: element.right.min(window.right),
        bottom: element.bottom.min(window.bottom),
    };
    (bounds.left < bounds.right && bounds.top < bounds.bottom).then_some(bounds)
}

#[cfg(test)]
#[test]
fn bounds_are_clipped_to_the_window_and_empty_ones_are_dropped() {
    let rect = |left, top, right, bottom| RECT {
        left,
        top,
        right,
        bottom,
    };
    let window = rect(100, 100, 500, 400);
    assert_eq!(
        visible_bounds(rect(120, 130, 220, 160), window),
        Some(Bounds {
            left: 120,
            top: 130,
            right: 220,
            bottom: 160,
        })
    );
    assert_eq!(
        visible_bounds(rect(450, 380, 620, 460), window),
        Some(Bounds {
            left: 450,
            top: 380,
            right: 500,
            bottom: 400,
        })
    );
    for hidden in [
        rect(0, 0, 0, 0),
        rect(600, 120, 700, 160),
        rect(-32000, -32000, -31840, -31972),
    ] {
        assert_eq!(visible_bounds(hidden, window), None);
    }
}

impl UiEvents for NativeUiEvents {
    fn discard_pending(&mut self) {
        self.session.dialog_invoke.take();
        self.session.invoke_evidence.borrow_mut().take();
        let _guard = self.index.lock().unwrap();
        while self.pending.try_recv().is_ok() {}
    }

    fn next_event(&mut self, timeout: Duration) -> Option<UiEvent> {
        if self.session.dialog_invoke.borrow().is_some() {
            return self.next_save_event(timeout);
        }
        let started = Instant::now();
        let mut watch = self.session.invoke_evidence.borrow_mut();
        if !timeout.is_zero()
            && let Some(owner) = self.session.bound_owner
            && let Some(evidence) = watch.as_mut()
            && let Some(element) = evidence.element.take()
        {
            if self.probes.is_none() {
                self.probes = start_invoke_worker(self.send.clone());
            }
            if let Some(probes) = &self.probes {
                let _ = probes.try_send(InvokeProbe {
                    window: self.session.window.0 as isize,
                    owner,
                    element,
                    before: evidence.before.clone(),
                    wanted: evidence.wanted.clone(),
                    cancelled: evidence.cancelled.clone(),
                    started,
                    timeout,
                });
            }
        }
        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            let Some(message) = (!remaining.is_zero())
                .then(|| self.pending.recv_timeout(remaining).ok())
                .flatten()
                .filter(|_| started.elapsed() < timeout)
            else {
                watch.take();
                return None;
            };
            match message {
                NativeEvent::Uia(event) => {
                    if watch
                        .as_ref()
                        .is_some_and(|evidence| evidence.event == event)
                    {
                        watch.take();
                    }
                    return Some(event);
                }
                NativeEvent::InvokeChanged(before) => {
                    if watch
                        .as_ref()
                        .is_some_and(|evidence| Arc::ptr_eq(&evidence.before, &before))
                    {
                        return watch.take().map(|evidence| evidence.event);
                    }
                }
            }
        }
    }
}

impl NativeUiEvents {
    fn next_save_event(&mut self, timeout: Duration) -> Option<UiEvent> {
        let mut watched = self.session.dialog_invoke.borrow_mut();
        let invoke = watched.as_ref()?;
        let start = Instant::now();
        loop {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                watched.take();
                return None;
            }
            let dialog_open = unsafe { IsWindow(Some(self.session.window)) }.as_bool();
            if let Some(event) = invoke.verified_event(dialog_open) {
                watched.take();
                return Some(event);
            }
            if let Ok(NativeEvent::Uia(event)) = self
                .pending
                .recv_timeout(remaining.min(Duration::from_millis(20)))
                && event != invoke.expected
            {
                return Some(event);
            }
        }
    }
}

#[cfg(test)]
mod save_tests {
    use super::*;

    #[test]
    fn save_requires_a_written_file_and_a_closed_dialog() {
        let path = std::env::temp_dir().join(format!(
            "howlpc-save-evidence-{}-{}.txt",
            std::process::id(),
            GENERATION.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, "existing").unwrap();
        let expected = UiEvent {
            source: ElementRef { snapshot: 1, id: 1 },
            kind: ChangeKind::Invoked,
        };
        let attempt = SaveAttempt::new(
            expected,
            Some(path.to_string_lossy().into_owned()),
            None,
            false,
        );
        let cancelled = attempt.verified_event(false);
        fs::write(&path, "replacement").unwrap();
        let still_open = attempt.verified_event(true);
        let saved = attempt.verified_event(false);
        fs::remove_file(path).unwrap();

        assert_eq!(cancelled, None);
        assert_eq!(still_open, None);
        assert_eq!(saved, Some(expected));
    }
}

fn invoke_control_state(
    pid: u32,
    element: &IUIAutomationElement,
    active: impl Fn() -> bool,
) -> Option<InvokeState> {
    if !active() || unsafe { element.CurrentProcessId() }.ok()? as u32 != pid {
        return None;
    }
    let name = active()
        .then(|| {
            unsafe { element.CurrentName() }
                .ok()
                .map(|name| name.to_vec())
        })
        .flatten();
    let enabled = active()
        .then(|| {
            unsafe { element.CurrentIsEnabled() }
                .ok()
                .map(|enabled| enabled.as_bool())
        })
        .flatten();
    active().then_some(InvokeState {
        name,
        enabled,
        ..InvokeState::default()
    })
}

fn current_value(element: &IUIAutomationElement) -> Option<Vec<u16>> {
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
            .ok()?;
    Some(unsafe { pattern.CurrentValue() }.ok()?.to_vec())
}

fn window_owner(window: HWND) -> Option<(u32, u32)> {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    (thread != 0 && pid != 0).then_some((thread, pid))
}

fn window_caption(window: HWND) -> Option<Vec<u16>> {
    let mut buffer = [0; 4096];
    let len = unsafe { GetWindowTextW(window, &mut buffer) } as usize;
    (len > 0 && len < buffer.len() - 1).then(|| buffer[..len].to_vec())
}

#[cfg(test)]
mod invoke_tests {
    use super::{InvokeState, WindowText};

    fn text(lines: &[&str]) -> WindowText {
        lines
            .iter()
            .map(|line| line.encode_utf16().collect())
            .collect()
    }

    fn button_fixture(caption: &str, enabled: bool) -> InvokeState {
        InvokeState {
            caption: Some(caption.encode_utf16().collect()),
            name: Some("Apply".encode_utf16().collect()),
            enabled: Some(enabled),
            text: Some(text(&["Apply", "Ready"])),
            moving: vec![false, false],
        }
    }

    #[test]
    fn invoke_diff_requires_an_observed_transition() {
        let before = button_fixture("Settings", true);
        assert!(!before.changed_to(&button_fixture("Settings", true)));
        assert!(!before.changed_to(&InvokeState::default()));
        assert!(!InvokeState::default().changed_to(&before));
        assert!(before.changed_to(&button_fixture("Settings applied", true)));
        assert!(before.changed_to(&button_fixture("Settings", false)));
        let mut renamed = button_fixture("Settings", true);
        renamed.name = Some("Applied".encode_utf16().collect());
        assert!(before.changed_to(&renamed));
        let mut status_line = button_fixture("Settings", true);
        status_line.text = Some(text(&["Apply", "Saved"]));
        assert!(before.changed_to(&status_line));
        status_line.text = None;
        assert!(!before.changed_to(&status_line));
    }

    #[test]
    fn text_that_changes_on_its_own_is_not_evidence() {
        let before = InvokeState::default().with_text(
            Some(text(&["Apply", "Ready", "12:00:01"])),
            Some(text(&["Apply", "Ready", "12:00:02"])),
        );
        let after = |lines: &[&str]| InvokeState {
            text: Some(text(lines)),
            ..InvokeState::default()
        };
        assert!(!before.changed_to(&after(&["Apply", "Ready", "12:00:03"])));
        assert!(before.changed_to(&after(&["Apply", "Saved", "12:00:03"])));
        assert!(before.changed_to(&after(&["Apply", "Ready", "12:00:03", "Saved"])));

        let unsettled = InvokeState::default().with_text(
            Some(text(&["Apply", "Ready"])),
            Some(text(&["Apply", "Ready", "Loading"])),
        );
        assert_eq!(unsettled.text, None);
        assert!(!unsettled.changed_to(&after(&["Apply", "Saved"])));
        let unread = InvokeState::default().with_text(None, Some(text(&["Apply", "Ready"])));
        assert_eq!(unread.text, None);
    }
}

fn cached_runtime_id(element: &IUIAutomationElement) -> Result<RuntimeId> {
    let mut value = unsafe { element.GetCachedPropertyValue(UIA_RuntimeIdPropertyId)? };
    let stored = unsafe { &*value.Anonymous.Anonymous };
    let result = if stored.vt == VT_ARRAY | VT_I4 {
        read_runtime_id(unsafe { stored.Anonymous.parray })
    } else {
        Err(Error::from_hresult(E_FAIL))
    };
    unsafe { VariantClear(&mut value)? };
    result
}

pub(crate) fn current_runtime_id(element: &IUIAutomationElement) -> Option<RuntimeId> {
    let array = unsafe { element.GetRuntimeId() }.ok()?;
    let id = read_runtime_id(array).ok();
    unsafe {
        let _ = SafeArrayDestroy(array);
    }
    id
}

fn read_runtime_id(array: *const SAFEARRAY) -> Result<RuntimeId> {
    if array.is_null() || unsafe { SafeArrayGetDim(array) } != 1 {
        return Err(Error::from_hresult(E_FAIL));
    }
    let low = unsafe { SafeArrayGetLBound(array, 1)? };
    let high = unsafe { SafeArrayGetUBound(array, 1)? };
    if !(1..=64).contains(&(i64::from(high) - i64::from(low) + 1)) {
        return Err(Error::from_hresult(E_FAIL));
    }
    (low..=high)
        .map(|i| {
            let mut part = 0i32;
            unsafe { SafeArrayGetElement(array, &i, (&mut part as *mut i32).cast())? };
            Ok(part)
        })
        .collect()
}

#[implement(
    IUIAutomationEventHandler,
    IUIAutomationPropertyChangedEventHandler,
    IUIAutomationFocusChangedEventHandler
)]
struct Events {
    send: SyncSender<NativeEvent>,
    index: EventIndex,
    input: InputWatch,
}

impl Events {
    fn emit(&self, sender: Ref<IUIAutomationElement>, kind: ChangeKind, value: Option<&[u16]>) {
        let Some(sender) = sender.as_ref() else {
            return;
        };
        let Ok(id) = cached_runtime_id(sender) else {
            return;
        };
        let watch = {
            let Ok(index) = self.index.lock() else { return };
            let Some(&source) = index.get(&id) else {
                return;
            };
            let event = UiEvent { source, kind };
            let _ = self.send.try_send(NativeEvent::Uia(event));
            self.input.lock().ok().and_then(|watch| {
                watch
                    .as_ref()
                    .filter(|watch| watch.expected == event)
                    .cloned()
            })
        };
        if let Some(watch) = watch
            && watch.value.as_deref().is_none_or(|expected| match value {
                Some(value) => value == expected,
                None => cached_value_matches(sender, expected)
                    .unwrap_or_else(|| document_text_matches(sender, expected)),
            })
        {
            let _ = watch.send.try_send(());
        }
    }
}

fn cached_value_matches(sender: &IUIAutomationElement, expected: &[u16]) -> Option<bool> {
    let mut value =
        unsafe { sender.GetCachedPropertyValueEx(UIA_ValueValuePropertyId, true) }.ok()?;
    let stored = unsafe { &*value.Anonymous.Anonymous };
    let matches =
        (stored.vt == VT_BSTR).then(|| unsafe { &stored.Anonymous.bstrVal[..] } == expected);
    unsafe {
        let _ = VariantClear(&mut value);
    }
    matches
}

fn document_text_matches(sender: &IUIAutomationElement, expected: &[u16]) -> bool {
    let limit = i32::try_from(expected.len().saturating_add(1)).unwrap_or(i32::MAX);
    unsafe {
        sender
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .and_then(|pattern| pattern.DocumentRange())
            .and_then(|range| range.GetText(limit))
    }
    .is_ok_and(|text| &text[..] == expected)
}

#[cfg(test)]
pub(crate) fn assert_document_text(element: &IUIAutomationElement, text: &str) {
    let mut value: Vec<_> = text.encode_utf16().collect();
    assert!(document_text_matches(element, &value));
    value.pop();
    assert!(!document_text_matches(element, &value));
}

#[allow(non_snake_case)]
impl IUIAutomationEventHandler_Impl for Events_Impl {
    fn HandleAutomationEvent(
        &self,
        sender: Ref<IUIAutomationElement>,
        event: UIA_EVENT_ID,
    ) -> Result<()> {
        #[allow(non_upper_case_globals)]
        let kind = match event {
            UIA_Invoke_InvokedEventId => ChangeKind::Invoked,
            UIA_Text_TextChangedEventId => ChangeKind::ValueChanged,
            UIA_SelectionItem_ElementSelectedEventId
            | UIA_SelectionItem_ElementAddedToSelectionEventId => ChangeKind::SelectionChanged,
            _ => return Ok(()),
        };
        self.emit(sender, kind, None);
        Ok(())
    }
}

#[allow(non_snake_case)]
impl IUIAutomationPropertyChangedEventHandler_Impl for Events_Impl {
    fn HandlePropertyChangedEvent(
        &self,
        sender: Ref<IUIAutomationElement>,
        property: UIA_PROPERTY_ID,
        new_value: &VARIANT,
    ) -> Result<()> {
        #[allow(non_upper_case_globals)]
        let kind = match property {
            UIA_ValueValuePropertyId => ChangeKind::ValueChanged,
            UIA_ToggleToggleStatePropertyId => ChangeKind::StateChanged,
            UIA_SelectionItemIsSelectedPropertyId => ChangeKind::SelectionChanged,
            UIA_ScrollVerticalScrollPercentPropertyId
            | UIA_ScrollHorizontalScrollPercentPropertyId => ChangeKind::Scrolled,
            _ => return Ok(()),
        };
        let stored = unsafe { &*new_value.Anonymous.Anonymous };
        let value = (kind == ChangeKind::ValueChanged && stored.vt == VT_BSTR)
            .then(|| unsafe { &stored.Anonymous.bstrVal[..] });
        self.emit(sender, kind, value);
        Ok(())
    }
}

#[allow(non_snake_case)]
impl IUIAutomationFocusChangedEventHandler_Impl for Events_Impl {
    fn HandleFocusChangedEvent(&self, sender: Ref<IUIAutomationElement>) -> Result<()> {
        self.emit(sender, ChangeKind::FocusChanged, None);
        Ok(())
    }
}

fn is_editable_combo(element: &IUIAutomationElement) -> bool {
    let has_value = cached_bool(element, UIA_IsValuePatternAvailablePropertyId).unwrap_or(false);
    let read_only = cached_bool(element, UIA_ValueIsReadOnlyPropertyId).unwrap_or(false);
    has_value && !read_only
}

fn cached_bool(element: &IUIAutomationElement, property: UIA_PROPERTY_ID) -> Option<bool> {
    let mut value = unsafe { element.GetCachedPropertyValue(property) }.ok()?;
    let stored = unsafe { &*value.Anonymous.Anonymous };
    let result = (stored.vt == VT_BOOL).then(|| unsafe { stored.Anonymous.boolVal.as_bool() });
    let _ = unsafe { VariantClear(&mut value) };
    result
}
