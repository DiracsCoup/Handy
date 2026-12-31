use super::{change, Message};
use std::{sync::mpsc::Receiver, thread, time::Duration};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::*,
};
use windows::Win32::{
    System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    },
    UI::{Accessibility::*, Input::KeyboardAndMouse::*},
};

pub(super) fn foreground() -> usize {
    unsafe { GetForegroundWindow().0 as usize }
}

const LOST: &str = "Inline text field or caret changed. Check transcription history.";

pub(super) fn run(window: usize, rx: Receiver<Message>) {
    // All COM objects are confined to this MTA and dropped before uninitializing.
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        let result = serve(window, rx);
        CoUninitialize();
        if let Err(reason) = result {
            log::warn!("Inline dictation stopped: {reason}");
        }
    }
}

fn serve(window: usize, rx: Receiver<Message>) -> Result<(), &'static str> {
    let automation: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|_| LOST)?;
    let element = unsafe { automation.GetFocusedElement() }.map_err(|_| LOST)?;
    let focused = || unsafe {
        window != 0
            && foreground() == window
            && automation
                .GetFocusedElement()
                .and_then(|now| automation.CompareElements(&element, &now))
                .is_ok_and(|same| same.as_bool())
            && element.CurrentIsPassword().is_ok_and(|v| !v.as_bool())
    };
    if !focused() {
        return Err(LOST);
    }
    let field = Field::open(&element);
    let original = field.as_ref().and_then(Field::read);
    let mut draft = String::new();
    while let Ok(mut msg) = rx.recv() {
        // Collapse superseded hypotheses, but never discard a stop/cancel barrier.
        while matches!(msg, Message::Draft(_)) {
            match rx.try_recv() {
                Ok(next) => msg = next,
                Err(_) => break,
            }
        }
        let (next, reply) = match msg {
            Message::Draft(text) => {
                if original.is_none() || text == draft || text.chars().any(char::is_control) {
                    continue;
                }
                (text, None)
            }
            Message::Finish(text, reply) => {
                if !focused() {
                    return Err(LOST);
                }
                if draft.is_empty() {
                    if let (Some(field), Some(initial)) = (&field, &original) {
                        if !initial.matches(field, "") {
                            return Err(LOST);
                        }
                    }
                    let _ = reply.send(Ok(false));
                    return Ok(());
                }
                (text, Some(reply))
            }
            Message::Cancel if draft.is_empty() => return Ok(()),
            Message::Cancel => (String::new(), None),
        };
        let field = field.as_ref().ok_or(LOST)?;
        let initial = original.as_ref().ok_or(LOST)?;
        if !focused() || !initial.matches(field, &draft) {
            return Err(LOST);
        }
        let (remove, insert) = change(&draft, &next);
        if !remove.is_empty() || !insert.is_empty() {
            match field {
                Field::Native(edit) => edit.replace(&initial.before, &draft, remove, insert)?,
                Field::Accessible(pattern) => replace_range(pattern, remove, insert, &focused)?,
            }
            // SendInput returns before editors have applied the keystrokes.
            let mut attempts = 0;
            while !initial.matches(field, &next) {
                if attempts >= 30 || !focused() {
                    return Err(LOST);
                }
                thread::sleep(Duration::from_millis(15));
                attempts += 1;
            }
        }
        if let Some(reply) = reply {
            let _ = reply.send(Ok(true));
            return Ok(());
        }
        if next.is_empty() {
            return Ok(());
        }
        draft = next;
    }
    Ok(())
}

fn replace_range(
    field: &IUIAutomationTextPattern,
    remove: &str,
    insert: &str,
    focused: impl Fn() -> bool,
) -> Result<(), &'static str> {
    if !remove.is_empty() {
        // Never issue a guessed number of backspaces. Verify the actual selected text.
        let range = caret(field).ok_or(LOST)?;
        unsafe {
            range
                .MoveEndpointByUnit(
                    TextPatternRangeEndpoint_Start,
                    TextUnit_Character,
                    -(remove.chars().count() as i32),
                )
                .map_err(|_| LOST)?;
            if range.GetText(-1).map_err(|_| LOST)?.to_string() != remove || !focused() {
                return Err(LOST);
            }
            range.Select().map_err(|_| LOST)?;
            if !selection(field)
                .ok_or(LOST)?
                .Compare(&range)
                .is_ok_and(|v| v.as_bool())
            {
                return Err(LOST);
            }
        }
    }
    if !focused() {
        return Err(LOST);
    }
    type_text(insert)
}
fn selection(field: &IUIAutomationTextPattern) -> Option<IUIAutomationTextRange> {
    unsafe {
        let ranges = field.GetSelection().ok()?;
        if ranges.Length().ok()? != 1 {
            return None;
        }
        ranges.GetElement(0).ok()
    }
}

fn caret(field: &IUIAutomationTextPattern) -> Option<IUIAutomationTextRange> {
    let range = selection(field)?;
    unsafe {
        (range
            .CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                &range,
                TextPatternRangeEndpoint_End,
            )
            .ok()?
            == 0)
            .then_some(range)
    }
}

enum Field {
    Native(Edit),
    Accessible(IUIAutomationTextPattern),
}

impl Field {
    fn open(element: &IUIAutomationElement) -> Option<Self> {
        unsafe {
            if let Ok(hwnd) = element.CurrentNativeWindowHandle() {
                let mut name = [0; 256];
                let len = GetClassNameW(hwnd, &mut name);
                let class = String::from_utf16_lossy(&name[..len as usize]).to_ascii_lowercase();
                if class == "edit" || class.starts_with("windowsforms10.edit.") {
                    return Some(Self::Native(Edit(hwnd)));
                }
            }
            let kind = element.CurrentControlType().ok()?;
            if kind != UIA_EditControlTypeId && kind != UIA_DocumentControlTypeId {
                return None;
            }
            element
                .GetCurrentPatternAs(UIA_TextPatternId)
                .ok()
                .map(Self::Accessible)
        }
    }

    fn read(&self) -> Option<Context> {
        match self {
            Self::Native(edit) => edit.read(),
            Self::Accessible(pattern) => snapshot(pattern),
        }
    }
}

// Standard EDIT controls may lack TextPattern. Use their UTF-16 offsets and
// targeted messages so a held shortcut cannot alter an edit.
struct Edit(HWND);

impl Edit {
    fn send(&self, msg: u32, w: usize, l: isize) -> Option<usize> {
        let mut result = 0;
        unsafe {
            let mut gui = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            GetGUIThreadInfo(0, &mut gui).ok()?;
            if gui.hwndFocus != self.0
                || GetWindowLongW(self.0, GWL_STYLE) & (ES_PASSWORD | ES_READONLY) != 0
            {
                return None;
            }
            (SendMessageTimeoutW(
                self.0,
                msg,
                WPARAM(w),
                LPARAM(l),
                SMTO_ABORTIFHUNG,
                300,
                Some(&mut result),
            )
            .0 != 0)
                .then_some(result)
        }
    }

    fn read(&self) -> Option<Context> {
        let len = self.send(WM_GETTEXTLENGTH, 0, 0)?;
        if len >= 65535 {
            return None;
        }
        let mut buf = vec![0u16; len + 1];
        if self.send(WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize)? != len {
            return None;
        }
        let pos = self.send(0x00B0, 0, 0)?; // EM_GETSEL
        let start = pos & 0xffff;
        if start != pos >> 16 || start > len {
            return None;
        }
        Some(Context {
            before: String::from_utf16(&buf[..start]).ok()?,
            after: String::from_utf16(&buf[start..len]).ok()?,
        })
    }

    fn replace(
        &self,
        before: &str,
        draft: &str,
        remove: &str,
        insert: &str,
    ) -> Result<(), &'static str> {
        let end = before.encode_utf16().count() + draft.encode_utf16().count();
        let start = end - remove.encode_utf16().count();
        let buf: Vec<u16> = insert.encode_utf16().chain([0]).collect();
        self.send(0x00B1, start, end as isize).ok_or(LOST)?; // EM_SETSEL
        self.send(0x00C2, 1, buf.as_ptr() as isize).ok_or(LOST)?; // EM_REPLACESEL
        Ok(())
    }
}

struct Context {
    before: String,
    after: String,
}

impl Context {
    fn matches(&self, field: &Field, draft: &str) -> bool {
        field.read().is_some_and(|now| {
            now.before.strip_prefix(&self.before) == Some(draft) && now.after == self.after
        })
    }
}

fn snapshot(field: &IUIAutomationTextPattern) -> Option<Context> {
    // Bound reads for editors exposing an entire document as one accessibility node.
    const LIMIT: i32 = 65536;
    let cursor = caret(field)?;
    unsafe {
        let left = field.DocumentRange().ok()?;
        let right = left.Clone().ok()?;
        left.MoveEndpointByRange(
            TextPatternRangeEndpoint_End,
            &cursor,
            TextPatternRangeEndpoint_Start,
        )
        .ok()?;
        right
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_Start,
                &cursor,
                TextPatternRangeEndpoint_End,
            )
            .ok()?;
        let before = left.GetText(LIMIT).ok()?;
        let after = right.GetText(LIMIT).ok()?;
        if before.len() >= LIMIT as usize || after.len() >= LIMIT as usize {
            return None;
        }
        Some(Context {
            before: before.to_string(),
            after: after.to_string(),
        })
    }
}

fn type_text(text: &str) -> Result<(), &'static str> {
    // VK_PACKET delivers literal UTF-16 without touching the clipboard or
    // releasing the user's push-to-talk modifiers. Delete only a verified selection.
    let mut events = Vec::new();
    for code in text
        .encode_utf16()
        .map(Some)
        .chain(text.is_empty().then_some(None))
    {
        for up in [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP] {
            let key = KEYBDINPUT {
                wVk: if code.is_none() {
                    VK_DELETE
                } else {
                    VIRTUAL_KEY(0)
                },
                wScan: code.unwrap_or_default(),
                dwFlags: if code.is_some() {
                    KEYEVENTF_UNICODE | up
                } else {
                    up
                },
                ..Default::default()
            };
            events.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: key },
            });
        }
    }
    let count = unsafe { SendInput(&events, std::mem::size_of::<INPUT>() as i32) };
    (count as usize == events.len())
        .then_some(())
        .ok_or("Inline input was blocked")
}
