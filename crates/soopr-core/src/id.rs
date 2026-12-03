use slotmap::new_key_type;

new_key_type! {
    /// Generational arena identifier for a managed client window.
    pub struct WindowId;
    /// Generational arena identifier for a workspace.
    pub struct WorkspaceId;
    /// Generational arena identifier for a physical or virtual output.
    pub struct OutputId;
    /// Generational arena identifier for an internal or leaf BSP split node.
    pub struct SplitNodeId;
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;

    use super::{OutputId, SplitNodeId, WindowId, WorkspaceId};

    #[test]
    fn arena_ids_insert_and_remove_cleanly() {
        let mut windows: SlotMap<WindowId, u32> = SlotMap::with_key();
        let mut workspaces: SlotMap<WorkspaceId, u32> = SlotMap::with_key();
        let mut outputs: SlotMap<OutputId, u32> = SlotMap::with_key();
        let mut nodes: SlotMap<SplitNodeId, u32> = SlotMap::with_key();

        let win = windows.insert(1);
        let ws = workspaces.insert(2);
        let out = outputs.insert(3);
        let node = nodes.insert(4);

        assert_eq!(windows.remove(win), Some(1));
        assert_eq!(workspaces.remove(ws), Some(2));
        assert_eq!(outputs.remove(out), Some(3));
        assert_eq!(nodes.remove(node), Some(4));
        assert!(windows.get(win).is_none());
    }
}
