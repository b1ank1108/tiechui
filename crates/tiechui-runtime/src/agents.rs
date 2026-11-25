use tiechui_protocol::ItemId;

/// An item id scoped to a specific sub-agent (`<agent>:<item>`).
///
/// Its inner `String` is private so unscoped root item ids cannot be passed where a sub-agent
/// item id is required; values are constructible only via [`scoped`].
///
/// ```compile_fail
/// use tiechui_runtime::agents::ScopedItemId;
/// let _ = ScopedItemId("root-id".into());
/// ```
///
/// ```compile_fail
/// use tiechui_protocol::ItemId;
/// use tiechui_runtime::ScopedKnownItem;
/// let _ = ScopedKnownItem::AssistantMessage {
///     id: ItemId("root-id".into()),
///     text: String::new(),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopedItemId(String);

/// Constructs a sub-agent-scoped item id (`<agent>:<item>`).
pub fn scoped(agent: &str, item: &str) -> ScopedItemId {
    ScopedItemId(format!("{agent}:{item}"))
}

impl ScopedItemId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    pub fn into_item_id(self) -> ItemId {
        ItemId(self.0)
    }

    pub fn to_item_id(&self) -> ItemId {
        ItemId(self.0.clone())
    }

    pub fn belongs_to(&self, agent: &str) -> bool {
        self.0
            .strip_prefix(agent)
            .is_some_and(|rest| rest.starts_with(':'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_id_formats_preserves_wire_value_and_checks_owner() {
        let id = scoped("ag-1", "call-7");
        assert_eq!(id.as_str(), "ag-1:call-7");
        assert!(id.belongs_to("ag-1"));
        assert!(!id.belongs_to("ag-10"));
        assert!(!id.belongs_to("ag"));
        assert_eq!(id.to_item_id(), ItemId("ag-1:call-7".into()));
        assert_eq!(id.clone().into_item_id(), ItemId("ag-1:call-7".into()));
        assert_eq!(id.into_string(), "ag-1:call-7");
    }
}
