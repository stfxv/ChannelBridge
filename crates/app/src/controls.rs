//! Writes to controls only what differs. AppKit lays a control out and draws it again after every
//! write, even if the value is the same.
use objc2_app_kit::{NSButton, NSControl, NSTextField};
use objc2_foundation::NSString;

pub(crate) fn show_text(field: &NSTextField, text: &str) {
    let text = NSString::from_str(text);
    if field.stringValue() != text {
        field.setStringValue(&text);
    }
}

pub(crate) fn show_title(button: &NSButton, title: &NSString) {
    if *button.title() != *title {
        button.setTitle(title);
    }
}

pub(crate) fn enable(control: &NSControl, enabled: bool) {
    if control.isEnabled() != enabled {
        control.setEnabled(enabled);
    }
}
