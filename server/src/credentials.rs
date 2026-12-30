//! Server-side Credentials (`0x2C`) form & autofill coordinator.
//!
//! Tracks password forms reported by [`crate::page_bridge`], pairs them with client
//! `NOW_BROWSER_CRED_SUGGESTIONS_MSG` replies, displays a native `AUTOFILL` popup when the client offers suggestions,
//! issues `NOW_BROWSER_CRED_FILL_REQ_MSG` on selection, and routes `NOW_BROWSER_CRED_FILL_RSP_MSG` values back to the
//! originating tab's DOM without logging secrets.

use std::collections::BTreeMap;

use now_browser_pdu::{
    CLIENT_ALLOCATED_ID, NowBrowserContext, NowBrowserCredFillReqMsg, NowBrowserCredFillRspMsg,
    NowBrowserCredFormMsg, NowBrowserCredSaveReqMsg, NowBrowserCredSuggestion, NowBrowserCredSuggestionsMsg,
    NowBrowserOrigin, NowBrowserPopupItem, NowBrowserPopupItemFlags, NowBrowserPopupItemType, NowBrowserPopupKeyboard,
    NowBrowserPopupKind, NowBrowserPopupShowMsg, NowBrowserRect,
};

struct TrackedForm {
    form: NowBrowserCredFormMsg,
    anchor: NowBrowserRect,
}

struct PendingAutofillPopup {
    form_id: u32,
    context: NowBrowserContext,
    field_ids: Vec<u32>,
    /// Maps popup `item_id` -> `credential_id`.
    items: BTreeMap<u32, String>,
}

/// Coordinates `0x2C` credential form lifecycles on the server.
#[derive(Default)]
pub(crate) struct CredentialManager {
    forms: BTreeMap<(u32, u32), TrackedForm>,
    popups: BTreeMap<u32, PendingAutofillPopup>,
    /// Maps `fill_request_id` -> `tab_id`.
    pending_fills: BTreeMap<u32, u32>,
    next_id: u32,
}

impl CredentialManager {
    fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if self.next_id == 0 {
            self.next_id = 1;
        }
        self.next_id
    }

    /// Records a newly focused fillable form reported by `page_bridge`.
    pub(crate) fn on_form(&mut self, form: NowBrowserCredFormMsg, anchor: NowBrowserRect) {
        self.forms
            .insert((form.context.tab_id, form.form_id), TrackedForm { form, anchor });
        while self.forms.len() > 64 {
            if let Some(first) = self.forms.keys().next().copied() {
                self.forms.remove(&first);
            }
        }
    }

    /// Builds a native `PopupShow(AUTOFILL)` menu for non-empty client suggestions, returning `(popup_id, msg)`.
    pub(crate) fn on_suggestions(
        &mut self,
        msg: NowBrowserCredSuggestionsMsg,
        popup_id: u32,
    ) -> Option<NowBrowserPopupShowMsg> {
        if msg.suggestions.is_empty() {
            return None;
        }
        let tracked = self.forms.get(&(msg.context.tab_id, msg.form_id))?;
        if tracked.form.context.document_id != msg.context.document_id {
            return None;
        }
        let field_ids: Vec<u32> = tracked.form.fields.iter().map(|f| f.field_id).collect();
        let mut popup_items = Vec::with_capacity(msg.suggestions.len());
        let mut item_map = BTreeMap::new();
        for (idx, suggestion) in msg.suggestions.into_iter().take(16).enumerate() {
            let item_id = u32::try_from(idx + 1).unwrap_or(1);
            let label = format_suggestion_label(&suggestion);
            popup_items.push(NowBrowserPopupItem {
                item_id,
                parent_id: 0,
                item_type: NowBrowserPopupItemType::COMMAND,
                flags: NowBrowserPopupItemFlags::ENABLED,
                icon: suggestion.icon,
                label,
                sublabel: suggestion.sublabel,
                accelerator: String::new(),
            });
            item_map.insert(item_id, suggestion.credential_id);
        }
        self.popups.insert(
            popup_id,
            PendingAutofillPopup {
                form_id: msg.form_id,
                context: msg.context,
                field_ids,
                items: item_map,
            },
        );
        Some(NowBrowserPopupShowMsg::new(
            popup_id,
            msg.context,
            NowBrowserPopupKind::AUTOFILL,
            NowBrowserPopupKeyboard::CAPTURE,
            tracked.anchor,
            popup_items,
        ))
    }

    /// Resolves a client `PopupRsp` for an autofill popup, returning `CredFillReq` if the user chose a credential.
    pub(crate) fn on_popup_answer(
        &mut self,
        popup_id: u32,
        selected_item: Option<u32>,
    ) -> Option<NowBrowserCredFillReqMsg> {
        let popup = self.popups.remove(&popup_id)?;
        let item_id = selected_item?;
        let credential_id = popup.items.get(&item_id)?.clone();
        let req_id = self.alloc_id();
        self.pending_fills.insert(req_id, popup.context.tab_id);
        Some(NowBrowserCredFillReqMsg::new(
            req_id,
            popup.form_id,
            popup.context,
            credential_id,
            popup.field_ids,
        ))
    }

    /// Resolves a client `CredFillRsp` into `(tab_id, values)` for DOM injection.
    pub(crate) fn on_fill_rsp(
        &mut self,
        rsp: NowBrowserCredFillRspMsg,
    ) -> Option<(u32, Vec<now_browser_pdu::NowBrowserCredFieldValue>)> {
        let tab_id = self.pending_fills.remove(&rsp.request_id())?;
        if rsp.to_result().is_err() || rsp.values().is_empty() {
            return None;
        }
        Some((tab_id, rsp.values().to_vec()))
    }

    /// Builds a `NOW_BROWSER_CRED_SAVE_REQ_MSG` for a submitted credential form.
    pub(crate) fn build_save_req(
        &mut self,
        context: NowBrowserContext,
        origin: NowBrowserOrigin,
        username: String,
        password: String,
    ) -> NowBrowserCredSaveReqMsg {
        let request_id = self.alloc_id();
        NowBrowserCredSaveReqMsg::new(request_id, context, origin, username, password)
    }

    /// Clears forms and pending autofill popups belonging to `tab_id` on navigation or tab close.
    pub(crate) fn clear_tab(&mut self, tab_id: u32) -> Vec<u32> {
        self.forms.retain(|&(t, _), _| t != tab_id);
        self.pending_fills.retain(|_, &mut t| t != tab_id);
        let gone: Vec<u32> = self
            .popups
            .iter()
            .filter(|(_, p)| p.context.tab_id == tab_id)
            .map(|(&id, _)| id)
            .collect();
        for id in &gone {
            self.popups.remove(id);
        }
        gone
    }

    pub(crate) fn clear_all(&mut self) {
        self.forms.clear();
        self.popups.clear();
        self.pending_fills.clear();
    }
}

fn format_suggestion_label(s: &NowBrowserCredSuggestion) -> String {
    if s.label.is_empty() {
        "Saved password".to_owned()
    } else {
        format!("Fill {}", s.label)
    }
}

#[cfg(test)]
mod tests {
    use now_browser_pdu::{NowBrowserCredField, NowBrowserCredFieldType, NowBrowserCredFieldValue, NowBrowserCredFormKind};

    use super::*;

    #[test]
    fn credential_manager_drives_autofill_popup_to_fill_rsp() {
        let mut mgr = CredentialManager::default();
        let ctx = NowBrowserContext { tab_id: 5, document_id: 2 };
        let origin = NowBrowserOrigin::new("https://login.test", "login.test");
        let form = NowBrowserCredFormMsg::new(
            1,
            ctx,
            NowBrowserCredFormKind::SIGN_IN,
            10,
            origin,
            vec![
                NowBrowserCredField::new(10, NowBrowserCredFieldType::USERNAME, "User"),
                NowBrowserCredField::new(11, NowBrowserCredFieldType::CURRENT_PASSWORD, "Pass"),
            ],
        );
        mgr.on_form(form, NowBrowserRect { x: 20, y: 80, width: 200, height: 24 });

        let popup = mgr
            .on_suggestions(
                NowBrowserCredSuggestionsMsg::new(
                    1,
                    ctx,
                    vec![NowBrowserCredSuggestion::new("cred-1", "ada@login.test", "login.test")],
                ),
                99,
            )
            .expect("autofill popup");
        assert_eq!(popup.kind, NowBrowserPopupKind::AUTOFILL);
        assert_eq!(popup.items.len(), 1);

        let fill_req = mgr.on_popup_answer(99, Some(1)).expect("fill req");
        assert_eq!(fill_req.credential_id, "cred-1");
        assert_eq!(fill_req.field_ids, [10, 11]);

        let (tab, values) = mgr
            .on_fill_rsp(NowBrowserCredFillRspMsg::new(
                fill_req.request_id,
                vec![
                    NowBrowserCredFieldValue::new(10, "ada@login.test"),
                    NowBrowserCredFieldValue::new(11, "secret"),
                ],
            ))
            .expect("fill rsp");
        assert_eq!(tab, 5);
        assert_eq!(values.len(), 2);
    }
}
