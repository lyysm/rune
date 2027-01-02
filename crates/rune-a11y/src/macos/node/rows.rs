//! Row-array, `AXRowCount`, and logical-index-aligned virtual-row queries for [`PlatformNode`].

#![allow(unsafe_code)]

use std::rc::Rc;

use rune_objc::foundation::{NSArray, NSInteger, NSNotFound, NSUInteger};
use rune_objc::{AnyObject, Retained, class, msg_send_super};

use crate::{NodeId, NodeRef, Role, common_filter as filter};

use super::super::context::Context;
use super::super::roles::NodeWrapper;
use super::super::table::{
    container_rows, effective_clip_rect, is_row_visible, is_visible_rows_container, row_count,
    supports_rows,
};
use super::super::{is_kind_of, ns_str_eq, ns_string, retained_array};
use super::PlatformNode;

/// Upper bound on how many slots a single `accessibilityRows` or
/// `accessibilityArrayAttributeValues:index:maxCount:` call will pad with the shared
/// unmounted-row placeholder (128 KiB of object pointers on 64-bit macOS). Larger virtual
/// containers still report their exact logical count and answer ranged lookups in `O(mounted)`.
pub(crate) const MAX_PADDED_VIRTUAL_ROWS: usize = 16_384;

const AX_ROWS_ATTR: &str = "AXRows";
const AX_CHILDREN_ATTR: &str = "AXChildren";

struct VirtualRowWindow {
    logical_count: usize,
    /// Mounted `(logical_0_based_slot, node_id)` pairs sorted strictly ascending by slot.
    mounted: Vec<(usize, NodeId)>,
    /// True when the container's filtered `AXChildren` sequence equals its mounted rows, so
    /// ranged `AXChildren` queries and `accessibilityIndexOfChild:` share the same logical index.
    children_are_rows: bool,
}

fn logical_row_slot(container_role: Role, row: &NodeRef<'_>) -> Option<usize> {
    match container_role {
        Role::ListBox => row.data().row_index().or_else(|| row.position_in_set()),
        Role::Table | Role::Grid | Role::TreeGrid => row.data().row_index(),
        _ => None,
    }
}

/// Returns the logical-slot mapping when `node` is a flat row container with fewer mounted rows
/// than its declared logical row count and every mounted row has a unique 0-based logical slot
/// strictly below that count.
fn virtual_row_window(node: &NodeRef<'_>) -> Option<VirtualRowWindow> {
    let role = node.role();
    if !matches!(role, Role::ListBox | Role::Table | Role::Grid | Role::TreeGrid) {
        return None;
    }
    let logical_count = usize::try_from(row_count(node)?).ok()?;
    let rows = container_rows(node);
    if logical_count <= rows.len() {
        return None;
    }
    let mut mounted = Vec::with_capacity(rows.len());
    for row in &rows {
        let slot = logical_row_slot(role, row)?;
        if slot >= logical_count {
            return None;
        }
        mounted.push((slot, row.id()));
    }
    mounted.sort_unstable_by_key(|&(slot, _)| slot);
    if mounted.windows(2).any(|w| w[0].0 == w[1].0) {
        return None;
    }
    let children_are_rows = node
        .filtered_children(filter)
        .map(|c| c.id())
        .eq(rows.iter().map(NodeRef::id));
    Some(VirtualRowWindow {
        logical_count,
        mounted,
        children_are_rows,
    })
}

fn mounted_in_range(mounted: &[(usize, NodeId)], start: usize, end: usize) -> &[(usize, NodeId)] {
    let lo = mounted.partition_point(|&(slot, _)| slot < start);
    let hi = mounted.partition_point(|&(slot, _)| slot < end);
    &mounted[lo..hi]
}

fn build_padded_slice(
    context: &Rc<Context>,
    mounted: &[(usize, NodeId)],
    start: usize,
    end: usize,
) -> Option<Retained<NSArray>> {
    let len = end.saturating_sub(start);
    if len == 0 {
        return Some(retained_array::<PlatformNode>(&[]));
    }
    let in_range = mounted_in_range(mounted, start, end);
    if in_range.len() == len {
        let nodes: Vec<Retained<PlatformNode>> = in_range
            .iter()
            .map(|&(_, id)| context.get_or_create_platform_node(id))
            .collect();
        return Some(retained_array(&nodes));
    }
    let placeholder = context.row_placeholder()?;
    let mut ptrs = vec![placeholder.as_ptr().cast_const(); len];
    let mut kept = Vec::with_capacity(in_range.len());
    for &(slot, id) in in_range {
        let node = context.get_or_create_platform_node(id);
        ptrs[slot - start] = node.as_objc_ptr().cast_const();
        kept.push(node);
    }
    // SAFETY: Every entry in `ptrs` points to either `placeholder` or a `Retained<PlatformNode>`
    // kept alive in `kept` for the duration of `NSArray::from_ptrs`, which retains each element.
    Some(unsafe { NSArray::from_ptrs(&ptrs) })
}

#[inline]
unsafe fn is_virtual_array_attr(attr: *const AnyObject) -> (bool, bool) {
    // SAFETY: Caller guarantees `attr` is null or a valid Objective-C object; `ns_string!` returns
    // a process-lifetime `NSString *`.
    let is_rows = unsafe { ns_str_eq(attr, ns_string!(AX_ROWS_ATTR)) };
    // SAFETY: Same as above.
    let is_children = !is_rows && unsafe { ns_str_eq(attr, ns_string!(AX_CHILDREN_ATTR)) };
    (is_rows, is_children)
}

impl PlatformNode {
    pub(super) fn row_count(&self) -> NSInteger {
        self.resolve(row_count).flatten().unwrap_or(0)
    }

    pub(super) fn rows(&self) -> Option<Retained<NSArray>> {
        self.resolve_with_context(|node, _, context| {
            if !supports_rows(node) {
                return None;
            }
            if let Some(win) = virtual_row_window(node)
                && win.logical_count <= MAX_PADDED_VIRTUAL_ROWS
                && let Some(arr) = build_padded_slice(context, &win.mounted, 0, win.logical_count)
            {
                return Some(arr);
            }
            let platform_nodes = container_rows(node)
                .into_iter()
                .map(|child| context.get_or_create_platform_node(child.id()))
                .collect::<Vec<Retained<PlatformNode>>>();
            Some(retained_array(&platform_nodes))
        })
        .flatten()
    }

    pub(super) fn visible_rows(&self) -> Option<Retained<NSArray>> {
        self.resolve_with_context(|node, _, context| {
            if !is_visible_rows_container(node) {
                return None;
            }
            let clip = effective_clip_rect(node);
            let platform_nodes = container_rows(node)
                .into_iter()
                .filter(|row| is_row_visible(row, clip))
                .map(|child| context.get_or_create_platform_node(child.id()))
                .collect::<Vec<Retained<PlatformNode>>>();
            Some(retained_array(&platform_nodes))
        })
        .flatten()
    }

    pub(super) fn selected_rows(&self) -> Option<Retained<NSArray>> {
        self.resolve_with_context(|node, _, context| {
            if !NodeWrapper(node).is_container_with_selectable_children() {
                return None;
            }
            let platform_nodes = container_rows(node)
                .into_iter()
                .filter(|item| item.is_selected() == Some(true))
                .map(|child| context.get_or_create_platform_node(child.id()))
                .collect::<Vec<Retained<PlatformNode>>>();
            Some(retained_array(&platform_nodes))
        })
        .flatten()
    }

    pub(super) fn array_attribute_count(&self, attr: *const AnyObject) -> NSUInteger {
        if attr.is_null() || !self.on_main_thread() {
            return 0;
        }
        // SAFETY: `attr` is non-null and passed from `accessibilityArrayAttributeCount:`.
        let (is_rows, is_children) = unsafe { is_virtual_array_attr(attr) };
        if is_rows || is_children {
            let count = self
                .resolve(|node| {
                    let win = virtual_row_window(node)?;
                    (is_rows || win.children_are_rows).then_some(win.logical_count)
                })
                .flatten();
            if let Some(count) = count {
                return count;
            }
        }
        // SAFETY: Forwards to `NSAccessibilityElement` outside `self.resolve` so re-entrant
        // `accessibilityRows` / `accessibilityChildren` lookups cannot overlap the tree lock.
        unsafe {
            msg_send_super![
                self.as_objc_ptr(),
                class!(NSAccessibilityElement),
                accessibilityArrayAttributeCount: attr
            ]
        }
    }

    pub(super) fn array_attribute_values(
        &self,
        attr: *const AnyObject,
        index: NSUInteger,
        max_count: NSUInteger,
    ) -> Option<Retained<NSArray>> {
        if attr.is_null() || !self.on_main_thread() {
            return None;
        }
        // SAFETY: `attr` is non-null and passed from `accessibilityArrayAttributeValues:index:maxCount:`.
        let (is_rows, is_children) = unsafe { is_virtual_array_attr(attr) };
        if is_rows || is_children {
            let slice = self
                .resolve_with_context(|node, _, context| {
                    let win = virtual_row_window(node)?;
                    if !is_rows && !win.children_are_rows {
                        return None;
                    }
                    if index >= win.logical_count || max_count == 0 {
                        return Some(retained_array::<PlatformNode>(&[]));
                    }
                    let end = index
                        .saturating_add(max_count.min(MAX_PADDED_VIRTUAL_ROWS))
                        .min(win.logical_count);
                    if mounted_in_range(&win.mounted, index, end).is_empty() {
                        return Some(retained_array::<PlatformNode>(&[]));
                    }
                    build_padded_slice(context, &win.mounted, index, end)
                })
                .flatten();
            if let Some(slice) = slice {
                return Some(slice);
            }
        }
        // SAFETY: Forwards to `NSAccessibilityElement` outside `self.resolve` so re-entrant
        // `accessibilityRows` / `accessibilityChildren` lookups cannot overlap the tree lock.
        let raw: *mut NSArray = unsafe {
            msg_send_super![
                self.as_objc_ptr(),
                class!(NSAccessibilityElement),
                accessibilityArrayAttributeValues: attr,
                index: index,
                maxCount: max_count
            ]
        };
        // SAFETY: `raw` is null or a valid `+0` `NSArray *`.
        unsafe { Retained::retain_raw(raw) }
    }

    pub(super) fn index_of_child(&self, child: *const AnyObject) -> NSUInteger {
        let not_found = NSNotFound as NSUInteger;
        if child.is_null() || !self.on_main_thread() {
            return not_found;
        }
        let (cls, _) = super::class::class_and_offset();
        // SAFETY: `child` is non-null and alive for the duration of `accessibilityIndexOfChild:`.
        if is_kind_of(unsafe { &*child }, cls) {
            // SAFETY: Verified above via `isKindOfClass:` that `child` is a `RuneA11yNode`.
            let child_id = unsafe { &*child.cast::<PlatformNode>() }
                .try_ivars()
                .map(|ivars| ivars.node_id);
            if let Some(child_id) = child_id {
                let resolved = self
                    .resolve(|node| {
                        let win = virtual_row_window(node)?;
                        if !win.children_are_rows {
                            return None;
                        }
                        Some(
                            win.mounted
                                .iter()
                                .find(|&&(_, id)| id == child_id)
                                .map_or(not_found, |&(slot, _)| slot),
                        )
                    })
                    .flatten();
                if let Some(idx) = resolved {
                    return idx;
                }
            }
        }
        // SAFETY: Forwards to `NSAccessibilityElement` outside `self.resolve`.
        unsafe {
            msg_send_super![
                self.as_objc_ptr(),
                class!(NSAccessibilityElement),
                accessibilityIndexOfChild: child
            ]
        }
    }
}
