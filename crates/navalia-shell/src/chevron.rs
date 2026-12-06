//! The Windows 11 taskbar's "show hidden icons" button, pressed through UI
//! Automation as a screen reader would.
//!
//! Invoking the button opens and closes the hidden-icons flyout exactly as a
//! click on it does. No key is sent, so the flyout never draws the keyboard
//! focus box that Win+B and Space left on its icons.

use windows::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Variant::VARIANT,
        },
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
            TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_InvokePatternId,
        },
        UI::WindowsAndMessaging::FindWindowExW,
    },
    core::{BSTR, PCWSTR, Result, w},
};

pub(crate) struct ComGuard(pub(crate) bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Paired with a successful `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// The automation id the taskbar gives every button of its notification area
/// (the chevron, the input indicator, network, volume, clock and so on).
const SYSTEM_TRAY_BUTTON: &str = "SystemTrayIcon";

/// The taskbar's child window that hosts its XAML buttons.
pub(crate) const XAML_HOST: PCWSTR = w!("Windows.UI.Composition.DesktopWindowContentBridge");

/// Presses the hidden-icons chevron of Explorer's taskbar. Returns false when
/// the button cannot be found or pressed (Windows 10, or no hidden icons).
///
/// Call it off the UI thread: UI Automation waits on Explorer.
pub(crate) fn press() -> bool {
    let Some(tray) = crate::taskbar::explorer_tray() else {
        return false;
    };
    // SAFETY: COM is initialised for this thread when needed and uninitialized on drop.
    unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
        press_in(tray).unwrap_or(false)
    }
}

unsafe fn press_in(tray: HWND) -> Result<bool> {
    // SAFETY: See `press`.
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let condition = automation.CreatePropertyCondition(
            UIA_AutomationIdPropertyId,
            &VARIANT::from(BSTR::from(SYSTEM_TRAY_BUTTON)),
        )?;
        let mut hosts = Vec::new();
        let mut prev = None;
        while let Ok(host) = FindWindowExW(Some(tray), prev, XAML_HOST, None) {
            hosts.push(host);
            prev = Some(host);
        }
        if hosts.is_empty() {
            hosts.push(tray);
        }
        let mut fallback = None;
        for host in hosts {
            let Ok(buttons) = automation
                .ElementFromHandle(host)
                .and_then(|root| root.FindAll(TreeScope_Descendants, &condition))
            else {
                continue;
            };
            for index in 0..buttons.Length()? {
                let button = buttons.GetElement(index)?;
                if is_known_chevron(&automation, &button)? {
                    let invoke: IUIAutomationInvokePattern =
                        button.GetCurrentPatternAs(UIA_InvokePatternId)?;
                    invoke.Invoke()?;
                    return Ok(true);
                }
                if fallback.is_none() && is_chevron(&automation, &button)? {
                    fallback = Some(button);
                }
            }
        }
        if let Some(button) = fallback {
            let invoke: IUIAutomationInvokePattern =
                button.GetCurrentPatternAs(UIA_InvokePatternId)?;
            invoke.Invoke()?;
            return Ok(true);
        }
        Ok(false)
    }
}

fn is_known_chevron_glyph(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(
        (chars.next(), chars.next()),
        (
            Some(
                '\u{E70E}'
                    | '\u{E70D}'
                    | '\u{E971}'
                    | '\u{E972}'
                    | '\u{E010}'
                    | '\u{E011}'
                    | '\u{E96D}'
                    | '\u{E96E}'
            ),
            None
        )
    )
}

unsafe fn is_known_chevron(
    automation: &IUIAutomation,
    button: &IUIAutomationElement,
) -> Result<bool> {
    // SAFETY: See `press`.
    unsafe {
        let walker = automation.RawViewWalker()?;
        let mut child = walker.GetFirstChildElement(button).ok();
        while let Some(element) = child {
            if is_known_chevron_glyph(&element.CurrentName()?.to_string()) {
                return Ok(true);
            }
            child = walker.GetNextSiblingElement(&element).ok();
        }
        Ok(false)
    }
}

/// The chevron's label is translated, so it is told apart by its face: a
/// single icon-font glyph. The input indicator next to it, the only other
/// plain button there, shows letters ("ENG").
unsafe fn is_chevron(automation: &IUIAutomation, button: &IUIAutomationElement) -> Result<bool> {
    // SAFETY: See `press`.
    unsafe {
        let walker = automation.RawViewWalker()?;
        let mut child = walker.GetFirstChildElement(button).ok();
        while let Some(element) = child {
            if is_icon_glyph(&element.CurrentName()?.to_string()) {
                return Ok(true);
            }
            child = walker.GetNextSiblingElement(&element).ok();
        }
        Ok(false)
    }
}

/// One character from the private use area, where Segoe Fluent Icons and
/// Segoe MDL2 Assets keep their glyphs.
fn is_icon_glyph(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some(c), None) if ('\u{E000}'..='\u{F8FF}').contains(&c)
    )
}

#[cfg(test)]
mod tests {
    use super::is_icon_glyph;

    #[test]
    fn only_a_single_icon_glyph_counts_as_the_chevron_face() {
        assert!(is_icon_glyph("\u{E971}"));
        assert!(!is_icon_glyph("ENG"));
        assert!(!is_icon_glyph(""));
        assert!(!is_icon_glyph("\u{E971}\u{E971}"));
        assert!(!is_icon_glyph("A"));
    }
}
