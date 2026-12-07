//! Immutable panel publications. Readers retain their last publication, so a
//! slow stream can coalesce skipped updates without keeping a replay queue.
use std::collections::BTreeMap;
use std::ffi::{c_char, CString};
use std::ptr;
use std::sync::Arc;

#[derive(Default, Clone)]
pub struct PanelFrame {
    fields: BTreeMap<Arc<[u8]>, Arc<[u8]>>,
}

impl PanelFrame {
    // Keys and values are complete JSON fragments from the node's encoder.
    // Raw newlines cannot occur in a fragment. An empty value removes a key.
    fn apply(previous: Option<&Self>, edits: &[u8]) -> Option<Self> {
        let mut next = previous.cloned().unwrap_or_default();
        if !edits.is_empty() {
            let mut lines = edits.split(|&b| b == b'\n');
            while let Some(key) = lines.next() {
                let value = lines.next()?;
                if key.is_empty() {
                    return None;
                }
                if value.is_empty() {
                    next.fields.remove(key);
                } else if let Some(slot) = next.fields.get_mut(key) {
                    *slot = Arc::from(value);
                } else {
                    next.fields.insert(Arc::from(key), Arc::from(value));
                }
            }
        }
        Some(next)
    }

    /// Build an immutable publication from Rust node values. Retain encoded
    /// bytes for fields that compare equal to the preceding producer sample.
    pub(crate) fn capture(
        previous: Option<&Self>,
        before: Option<&serde_json::Map<String, serde_json::Value>>,
        current: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<Self> {
        let mut next = previous.is_none().then(Self::default);
        for (key, value) in current {
            if before.and_then(|m| m.get(key)) == Some(value) {
                continue;
            }
            let frame = next.get_or_insert_with(|| previous.cloned().unwrap_or_default());
            let key: Arc<[u8]> = serde_json::to_vec(key).ok()?.into();
            frame
                .fields
                .insert(key, serde_json::to_vec(value).ok()?.into());
        }
        if let Some(before) = before {
            for key in before.keys().filter(|k| !current.contains_key(*k)) {
                let frame = next.get_or_insert_with(|| previous.cloned().unwrap_or_default());
                frame
                    .fields
                    .remove(serde_json::to_vec(key).ok()?.as_slice());
            }
        }
        next
    }

    pub(crate) fn event(&self, previous: Option<&Self>) -> Vec<u8> {
        let mut out = Vec::new();
        for (key, value) in &self.fields {
            if let Some(before) = previous {
                // Match the panel's item != previous.get(key) contract.
                match before.fields.get(key) {
                    Some(old) if Arc::ptr_eq(old, value) || old == value => continue,
                    None if value.as_ref() == b"null" => continue,
                    _ => {}
                }
            }
            if out.is_empty() {
                out.extend_from_slice(if previous.is_some() {
                    b"event: patch\ndata: {"
                } else {
                    b"event: snapshot\ndata: {"
                });
            } else {
                out.push(b',');
            }
            out.extend_from_slice(key);
            out.push(b':');
            out.extend_from_slice(value);
        }
        if out.is_empty() {
            return b": heartbeat\n\n".to_vec();
        }
        out.extend_from_slice(b"}\n\n");
        out
    }
}

/// # Safety
/// previous is null or a live frame. edits points to len readable bytes.
#[no_mangle]
pub unsafe extern "C" fn wevia_panel_apply(
    previous: *const PanelFrame,
    edits: *const u8,
    len: usize,
) -> *mut PanelFrame {
    if edits.is_null() || len > isize::MAX as usize {
        return ptr::null_mut();
    }
    std::panic::catch_unwind(|| {
        PanelFrame::apply(previous.as_ref(), std::slice::from_raw_parts(edits, len))
    })
    .ok()
    .flatten()
    .map(|frame| Box::into_raw(Box::new(frame)))
    .unwrap_or(ptr::null_mut())
}

/// # Safety
/// Both pointers must remain live for this call. previous may be null.
/// The caller releases the returned buffer with wevia_system_free.
#[no_mangle]
pub unsafe extern "C" fn wevia_panel_event(
    frame: *const PanelFrame,
    previous: *const PanelFrame,
) -> *mut c_char {
    std::panic::catch_unwind(|| CString::new(frame.as_ref()?.event(previous.as_ref())).ok())
        .ok()
        .flatten()
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// Called once per owned frame after its last reader finishes.
#[no_mangle]
pub unsafe extern "C" fn wevia_panel_drop(frame: *mut PanelFrame) {
    if !frame.is_null() {
        drop(Box::from_raw(frame));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_across_reversion_and_reuses_unchanged_fields() {
        let first = PanelFrame::apply(None, b"\"key\"\n1\n\"other\"\n[]").unwrap();
        let middle = PanelFrame::apply(Some(&first), b"\"key\"\n2").unwrap();
        let last = PanelFrame::apply(Some(&middle), b"\"key\"\n1\n\"new\"\ntrue").unwrap();
        assert!(Arc::ptr_eq(
            &first.fields[b"\"other\"".as_slice()],
            &last.fields[b"\"other\"".as_slice()]
        ));
        assert_eq!(
            last.event(Some(&first)),
            b"event: patch\ndata: {\"new\":true}\n\n"
        );
        let removed = PanelFrame::apply(Some(&last), b"\"new\"\n").unwrap();
        assert_eq!(removed.event(Some(&first)), b": heartbeat\n\n");
        assert_eq!(
            removed.event(None),
            b"event: snapshot\ndata: {\"key\":1,\"other\":[]}\n\n"
        );
    }
}
