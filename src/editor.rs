use crate::sense::Focus;
use std::{
    ptr::null_mut,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HWND as ComWindow,
        System::{Com::*, Variant::VARIANT},
        UI::Accessibility::*,
    },
    core::Interface,
};
use windows_sys::Win32::UI::Controls::{
    STATE_SYSTEM_INVISIBLE, STATE_SYSTEM_OFFSCREEN, STATE_SYSTEM_UNAVAILABLE,
};
use windows_sys::Win32::{
    Foundation::{GetLastError, HWND, POINT, RECT, SetLastError},
    Graphics::Gdi::MapWindowPoints,
    UI::WindowsAndMessaging::{
        ES_PASSWORD, ES_READONLY, GA_PARENT, GA_ROOT, GWL_STYLE, GetAncestor, GetClassNameW,
        GetClientRect, GetWindowLongW, GetWindowRect, IsChild, IsIconic, IsWindowVisible,
        OBJID_CLIENT, STATE_SYSTEM_FOCUSED, STATE_SYSTEM_PROTECTED, STATE_SYSTEM_READONLY,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl FieldRect {
    // The outer window may contain several independent scrolling panels.
    // A child can be WS_VISIBLE and focused even when an ancestor clips it completely.
    fn clipped(mut self, mut viewport: HWND, foreground: HWND) -> Field {
        unsafe {
            for _ in 0..128 {
                if viewport.is_null() {
                    return Field::Unavailable;
                }
                if IsWindowVisible(viewport) == 0 || IsIconic(viewport) != 0 {
                    return Field::Outside;
                }
                let mut r = RECT::default();
                if GetClientRect(viewport, &mut r) == 0 {
                    return Field::Unavailable;
                }
                SetLastError(0);
                if MapWindowPoints(
                    viewport,
                    null_mut(),
                    (&mut r as *mut RECT).cast::<POINT>(),
                    2,
                ) == 0
                    && GetLastError() != 0
                {
                    return Field::Unavailable;
                }
                match self.intersection(r) {
                    Field::At(part) => self = part,
                    other => return other,
                }
                if viewport == foreground {
                    return Field::At(self);
                }
                viewport = GetAncestor(viewport, GA_PARENT);
            }
        }
        Field::Unavailable
    }

    fn intersection(self, r: RECT) -> Field {
        let rect = Self {
            left: self.left.max(r.left),
            top: self.top.max(r.top),
            right: self.right.min(r.right),
            bottom: self.bottom.min(r.bottom),
        };
        if rect.right <= rect.left || rect.bottom <= rect.top {
            Field::Outside
        } else {
            Field::At(rect)
        }
    }
}

// Outside is a definitive blur, password, read-only control or offscreen field.
// Unavailable is a provider that has not answered the geometry query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    At(FieldRect),
    Outside,
    Unavailable,
}

#[derive(Default)]
pub struct FieldCache {
    last: Option<(Focus, FieldRect, Instant)>,
    recheck: Option<Instant>,
}

impl FieldCache {
    pub fn rechecking(&mut self, now: Instant) {
        if self.last.is_some() {
            self.recheck.get_or_insert(now);
        }
    }

    pub fn update(&mut self, focus: Focus, field: Field, now: Instant) {
        match field {
            Field::At(rect) => {
                self.last = Some((focus, rect, now));
                self.recheck = None;
            }
            Field::Outside => self.last = None,
            Field::Unavailable => {
                if self.get(focus, now).is_none() {
                    self.last = None;
                }
            }
        }
    }

    pub fn get(&self, focus: Focus, now: Instant) -> Option<FieldRect> {
        let (old, rect, confirmed) = self.last?;
        // Pages can replace the entire virtual editor without a new HWND or a focus event.
        if now.duration_since(confirmed) >= Duration::from_secs(2) {
            return None;
        }
        if focus == old {
            return Some(rect);
        }
        (focus.same_windows(old)
            && self
                .recheck
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(240)))
        .then_some(rect)
    }
}

pub fn native_field(focus: Focus) -> Option<Field> {
    let hwnd = focus.input();
    unsafe {
        if hwnd.is_null() || IsIconic(focus.foreground as HWND) != 0 || IsWindowVisible(hwnd) == 0 {
            return Some(Field::Outside);
        }
        let mut name = [0u16; 128];
        let n = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32);
        let class = String::from_utf16_lossy(&name[..n.max(0) as usize]).to_ascii_lowercase();
        let edit = class == "edit"
            || class.starts_with("richedit")
            || class.starts_with("windowsforms10.edit.");
        if edit && GetWindowLongW(hwnd, GWL_STYLE) & (ES_PASSWORD | ES_READONLY) != 0 {
            return Some(Field::Outside);
        }
        if class == "button" || class == "#32768" {
            return Some(Field::Outside);
        }
        if !edit && class != "scintilla" {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r) == 0 {
            return Some(Field::Unavailable);
        }
        Some(
            FieldRect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            }
            .clipped(
                if hwnd == focus.foreground as HWND {
                    hwnd
                } else {
                    GetAncestor(hwnd, GA_PARENT)
                },
                focus.foreground as HWND,
            ),
        )
    }
}

pub struct EditorReader {
    api: Option<IUIAutomation>,
    initialized: bool,
}
impl EditorReader {
    pub fn new() -> Self {
        unsafe {
            let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let api: Option<IUIAutomation> = initialized
                .then(|| CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok())
                .flatten();
            if let Some(timed) = api.as_ref().and_then(|a| a.cast::<IUIAutomation2>().ok()) {
                let _ = timed.SetConnectionTimeout(180);
                let _ = timed.SetTransactionTimeout(180);
            }
            Self { api, initialized }
        }
    }
    pub fn locate(&self, focus: Focus) -> Field {
        if let Some(field) = native_field(focus) {
            return field;
        }
        if !self.initialized {
            return Field::Unavailable;
        }
        let primary = self
            .api
            .as_ref()
            .and_then(|api| automation_editor(api, focus));
        match primary {
            Some(field @ (Field::At(_) | Field::Outside)) => field,
            _ => accessible_editor(focus).unwrap_or(Field::Unavailable),
        }
    }
}
impl Drop for EditorReader {
    fn drop(&mut self) {
        self.api.take();
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn eligible_state(flags: u32) -> bool {
    flags
        & (STATE_SYSTEM_PROTECTED
            | STATE_SYSTEM_READONLY
            | STATE_SYSTEM_INVISIBLE
            | STATE_SYSTEM_OFFSCREEN
            | STATE_SYSTEM_UNAVAILABLE)
        == 0
}

fn is_editor(el: &IUIAutomationElement, kind: UIA_CONTROLTYPE_ID) -> bool {
    unsafe {
        if !el.CurrentIsEnabled().is_ok_and(|v| v.as_bool()) {
            return false;
        }
        if [UIA_EditControlTypeId, UIA_ComboBoxControlTypeId].contains(&kind) {
            if !el.CurrentIsKeyboardFocusable().is_ok_and(|v| v.as_bool()) {
                return false;
            }
        } else if !el.CurrentHasKeyboardFocus().is_ok_and(|v| v.as_bool()) {
            return false;
        }
        if ![
            UIA_EditControlTypeId,
            UIA_ComboBoxControlTypeId,
            UIA_DocumentControlTypeId,
            UIA_CustomControlTypeId,
            UIA_PaneControlTypeId,
            UIA_GroupControlTypeId,
        ]
        .contains(&kind)
        {
            return false;
        }
        if let Ok(value) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            && let Ok(read_only) = value.CurrentIsReadOnly()
        {
            if read_only.as_bool() {
                return false;
            }
            if kind == UIA_EditControlTypeId {
                return true;
            }
            // A writable ValuePattern alone does not imply keyboard text entry.
        }
        if el
            .GetCurrentPatternAs::<IUIAutomationTextEditPattern>(UIA_TextEditPatternId)
            .is_ok()
        {
            return true;
        }
        if let Ok(legacy) = el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
            UIA_LegacyIAccessiblePatternId,
        ) && legacy.CurrentRole().ok() == Some(ROLE_SYSTEM_TEXT)
            && legacy.CurrentState().is_ok_and(eligible_state)
        {
            return true;
        }
        // A browser document or editable combobox can expose TextPattern even when read-only.
        if [
            UIA_DocumentControlTypeId,
            UIA_EditControlTypeId,
            UIA_ComboBoxControlTypeId,
        ]
        .contains(&kind)
            && let Ok(attr) = el
                .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                .and_then(|v| v.DocumentRange())
                .and_then(|r| r.GetAttributeValue(UIA_IsReadOnlyAttributeId))
        {
            return attr.vt() == windows::Win32::System::Variant::VT_BOOL
                && bool::try_from(&attr) == Ok(false);
        }
        false
    }
}

fn automation_editor(api: &IUIAutomation, focus: Focus) -> Option<Field> {
    unsafe {
        let foreground = focus.foreground as HWND;
        let mut el = api.GetFocusedElement().ok()?;
        let walker = api.RawViewWalker().ok()?;
        let mut owner: HWND = null_mut();
        let mut editor = None;
        for _ in 0..64 {
            if let Ok(hwnd) = el.CurrentNativeWindowHandle()
                && !hwnd.0.is_null()
            {
                if hwnd.0 != foreground
                    && IsChild(foreground, hwnd.0) == 0
                    && GetAncestor(hwnd.0, GA_ROOT) != foreground
                {
                    return None;
                }
                if owner.is_null() {
                    owner = hwnd.0;
                }
            }
            if editor.is_none() {
                if el.CurrentIsPassword().ok().is_some_and(|b| b.as_bool())
                    || el.CurrentIsOffscreen().ok().is_some_and(|b| b.as_bool())
                {
                    editor = Some(Field::Outside);
                } else {
                    let kind = el.CurrentControlType().ok()?;
                    if is_editor(&el, kind) {
                        let r = el.CurrentBoundingRectangle().ok()?;
                        if r.left >= r.right || r.top >= r.bottom {
                            return None;
                        }
                        editor = Some(Field::At(FieldRect {
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                        }));
                    } else if [
                        UIA_StatusBarControlTypeId,
                        UIA_ProgressBarControlTypeId,
                        UIA_ImageControlTypeId,
                        UIA_ButtonControlTypeId,
                        UIA_MenuItemControlTypeId,
                        UIA_CheckBoxControlTypeId,
                        UIA_RadioButtonControlTypeId,
                        UIA_HyperlinkControlTypeId,
                        UIA_EditControlTypeId,
                        UIA_ComboBoxControlTypeId,
                    ]
                    .contains(&kind)
                    {
                        editor = Some(Field::Outside);
                    }
                }
            } else if let Some(Field::At(rect)) = editor {
                if el.CurrentIsOffscreen().is_ok_and(|v| v.as_bool()) {
                    editor = Some(Field::Outside);
                } else if el
                    .GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                    .is_ok()
                {
                    let viewport = el.CurrentBoundingRectangle().ok()?;
                    editor = Some(rect.intersection(RECT {
                        left: viewport.left,
                        top: viewport.top,
                        right: viewport.right,
                        bottom: viewport.bottom,
                    }));
                }
            }
            if !owner.is_null()
                && let Some(field) = editor
            {
                return Some(match field {
                    Field::At(rect) => rect.clipped(owner, foreground),
                    other => other,
                });
            }
            // Stop at the requested window. Never walk the desktop in search of a text field.
            if el
                .CurrentNativeWindowHandle()
                .ok()
                .is_some_and(|h| h.0 == foreground)
            {
                break;
            }
            el = walker.GetParentElement(&el).ok()?;
        }
        None
    }
}

// MSAA can represent Qt/custom controls as child IDs or as separate IDispatch objects.
// Walk the actual focus chain. No mouse hit-test, text value or caret coordinates are used.
fn accessible_bounds(object: &IAccessible, child: &VARIANT) -> Option<FieldRect> {
    let (mut x, mut y, mut width, mut height) = (0, 0, 0, 0);
    unsafe {
        object
            .accLocation(&mut x, &mut y, &mut width, &mut height, child)
            .ok()?;
    }
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(FieldRect {
        left: x,
        top: y,
        right: x.checked_add(width)?,
        bottom: y.checked_add(height)?,
    })
}

fn accessible_editor(focus: Focus) -> Option<Field> {
    unsafe {
        let hwnd = focus.input();
        let mut raw = null_mut();
        AccessibleObjectFromWindow(
            ComWindow(hwnd),
            OBJID_CLIENT as u32,
            &IAccessible::IID,
            &mut raw,
        )
        .ok()?;
        if raw.is_null() {
            return None;
        }
        let mut object = IAccessible::from_raw(raw);
        let mut viewports = Vec::new();
        let mut child = VARIANT::from(0i32);
        for _ in 0..10 {
            let role = i32::try_from(&object.get_accRole(&child).ok()?).ok()? as u32;
            if role == ROLE_SYSTEM_TEXT {
                let state = i32::try_from(&object.get_accState(&child).ok()?).ok()? as u32;
                if !eligible_state(state) || state & STATE_SYSTEM_FOCUSED == 0 {
                    return Some(Field::Outside);
                }
                let mut rect = accessible_bounds(&object, &child)?;
                for viewport in viewports {
                    match rect.intersection(viewport) {
                        Field::At(part) => rect = part,
                        outside => return Some(outside),
                    }
                }
                return Some(rect.clipped(hwnd, focus.foreground as HWND));
            }
            if [
                ROLE_SYSTEM_CLIENT,
                ROLE_SYSTEM_PANE,
                ROLE_SYSTEM_DOCUMENT,
                ROLE_SYSTEM_LIST,
            ]
            .contains(&role)
            {
                if let Some(v) = accessible_bounds(&object, &child) {
                    viewports.push(RECT {
                        left: v.left,
                        top: v.top,
                        right: v.right,
                        bottom: v.bottom,
                    });
                }
            }
            if [
                ROLE_SYSTEM_STATICTEXT,
                ROLE_SYSTEM_STATUSBAR,
                ROLE_SYSTEM_PROGRESSBAR,
                ROLE_SYSTEM_GRAPHIC,
                ROLE_SYSTEM_PUSHBUTTON,
                ROLE_SYSTEM_LINK,
                ROLE_SYSTEM_CHECKBUTTON,
                ROLE_SYSTEM_MENUITEM,
            ]
            .contains(&role)
            {
                return Some(Field::Outside);
            }
            let next = object.accFocus().ok()?;
            if let Ok(dispatch) = IDispatch::try_from(&next) {
                let next = dispatch.cast::<IAccessible>().ok()?;
                if next == object {
                    break;
                }
                object = next;
                child = VARIANT::from(0i32);
            } else {
                let id = i32::try_from(&next).ok()?;
                if id <= 0 || i32::try_from(&child).ok() == Some(id) {
                    break;
                }
                child = VARIANT::from(id);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_outage_is_tolerated_but_stale_editor_expires_even_with_same_hwnd() {
        let focus = Focus {
            foreground: 3,
            control: 4,
            epoch: 5,
        };
        let rect = FieldRect {
            left: 50,
            top: 30,
            right: 280,
            bottom: 80,
        };
        let t = Instant::now();
        let mut cache = FieldCache::default();
        cache.update(focus, Field::At(rect), t);
        let later = t + Duration::from_millis(350);
        cache.update(focus, Field::Unavailable, later);
        assert_eq!(cache.get(focus, later), Some(rect));
        assert_eq!(cache.get(focus, t + Duration::from_secs(3)), None);
        cache.update(focus, Field::Outside, later);
        assert_eq!(cache.get(focus, later), None);
    }
}
