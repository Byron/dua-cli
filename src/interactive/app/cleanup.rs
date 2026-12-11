use std::collections::BTreeSet;

use dua::traverse::TreeIndex;

use super::{EntryDataBundle, tree_view::TreeView};

/// Return the indices of existing directories with the required cleanup markers.
pub fn cleanup_candidates(entries: &[EntryDataBundle], tree: &TreeView<'_>) -> BTreeSet<TreeIndex> {
    entries
        .iter()
        .filter(|entry| {
            entry.exists
                && entry.is_dir
                && dua::clean::is_cleanup_dir_name(entry.name.file_name().unwrap_or_default())
                && dua::clean::has_cleanup_markers(&tree.path_of(entry.index))
        })
        .map(|entry| entry.index)
        .collect()
}
