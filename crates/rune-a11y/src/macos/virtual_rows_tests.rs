//! Unit tests for macOS `NSAccessibility` virtualized row indexing, `AXRowCount`,
//! `AXARIAPosInSet`/`AXARIASetSize`, and `AXRowCountChanged` notifications.

#![allow(unsafe_code, clippy::undocumented_unsafe_blocks)]

use std::ops::Range;
use std::ptr;
use std::rc::Rc;

use rune_objc::foundation::{NSArray, NSInteger, NSNotFound, NSNumber, NSUInteger};
use rune_objc::{
    AnyObject, BOOL, NSString, Retained, Sel, Weak, class, from_objc_bool, msg_send, sel,
};

use crate::{
    A11yTree, ActionHandler, ActionRequest, Node, NodeId, Rect, Role, TreeId, TreeInfo,
    TreeUpdate, UpdateKind,
};

use super::context::{ActionHandlerWrapper, Context};
use super::event::{MacEventDiff, MacNotificationKind, QueuedEvent};
use super::node::PlatformNode;
use super::{is_kind_of, ns_string};

struct NoopActions;

impl ActionHandler for NoopActions {
    fn do_action(&mut self, _request: ActionRequest) {}
}

fn make_context(nodes: Vec<(NodeId, Node)>) -> Rc<Context> {
    let tree = A11yTree::new(
        TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(NodeId(0))),
            tree_id: TreeId::ROOT,
            focus: NodeId(0),
            kind: UpdateKind::Full,
        },
        true,
    );
    Context::new(Weak::default(), tree, Rc::new(ActionHandlerWrapper::new(NoopActions)))
}

fn row_id(slot: usize) -> NodeId {
    NodeId(1000 + slot as u64)
}

fn listbox_window_nodes(total: usize, mounted: Range<usize>) -> Vec<(NodeId, Node)> {
    let mut list = Node::new(Role::ListBox);
    list.set_label("Rows");
    list.set_size_of_set(total);
    list.set_children(mounted.clone().map(row_id).collect::<Vec<_>>());
    let mut nodes = vec![(NodeId(1), list)];
    for slot in mounted {
        let mut opt = Node::new(Role::ListBoxOption);
        opt.set_label(format!("Row {}", slot + 1));
        opt.set_position_in_set(slot);
        let y0 = (slot as f64) * 30.0;
        opt.set_bounds(Rect { x0: 0.0, y0, x1: 300.0, y1: y0 + 30.0 });
        nodes.push((row_id(slot), opt));
    }
    nodes
}

fn allowed(node: &PlatformNode, selector: Sel) -> bool {
    let ok: BOOL = unsafe { msg_send![node, isAccessibilitySelectorAllowed: selector] };
    from_objc_bool(ok)
}

fn ax_rows(node: &PlatformNode) -> Retained<NSArray> {
    let raw: *mut NSArray = unsafe { msg_send![node, accessibilityRows] };
    unsafe { Retained::retain_raw(raw) }.expect("expected AXRows array")
}

fn ax_children(node: &PlatformNode) -> Retained<NSArray> {
    let raw: *mut NSArray = unsafe { msg_send![node, accessibilityChildren] };
    unsafe { Retained::retain_raw(raw) }.expect("expected AXChildren array")
}

fn ax_row_count(node: &PlatformNode) -> NSInteger {
    unsafe { msg_send![node, accessibilityRowCount] }
}

fn ax_index(node: &PlatformNode) -> NSInteger {
    unsafe { msg_send![node, accessibilityIndex] }
}

fn ax_array_count(node: &PlatformNode, attr: *const AnyObject) -> NSUInteger {
    unsafe { msg_send![node, accessibilityArrayAttributeCount: attr] }
}

fn ax_array_values(
    node: &PlatformNode,
    attr: *const AnyObject,
    index: NSUInteger,
    max_count: NSUInteger,
) -> Retained<NSArray> {
    let raw: *mut NSArray = unsafe {
        msg_send![node, accessibilityArrayAttributeValues: attr, index: index, maxCount: max_count]
    };
    unsafe { Retained::retain_raw(raw) }.expect("expected array slice")
}

fn ax_index_of_child(node: &PlatformNode, child: *const AnyObject) -> NSUInteger {
    unsafe { msg_send![node, accessibilityIndexOfChild: child] }
}

fn ax_attr_isize(node: &PlatformNode, attr: *const AnyObject) -> Option<NSInteger> {
    let raw: *mut AnyObject = unsafe { msg_send![node, accessibilityAttributeValue: attr] };
    let obj = unsafe { Retained::retain_raw(raw) }?;
    assert!(is_kind_of(&obj, class!(NSNumber)), "expected NSNumber");
    Some(unsafe { &*obj.as_ptr().cast::<NSNumber>() }.integer_value())
}

fn ax_attr_names(node: &PlatformNode) -> Vec<String> {
    let raw: *mut NSArray = unsafe { msg_send![node, accessibilityAttributeNames] };
    let Some(arr) = (unsafe { Retained::retain_raw(raw) }) else {
        return Vec::new();
    };
    arr.to_vec()
        .into_iter()
        .filter(|obj| is_kind_of(obj, class!(NSString)))
        .map(|obj| unsafe { NSString::read_ptr(obj.as_ptr().cast_const()) })
        .collect()
}

fn ax_is_element(obj: &AnyObject) -> bool {
    let ok: BOOL = unsafe { msg_send![obj, isAccessibilityElement] };
    from_objc_bool(ok)
}

fn ax_value_str(obj: &AnyObject) -> Option<String> {
    let raw: *mut AnyObject = unsafe { msg_send![obj, accessibilityValue] };
    let val = unsafe { Retained::retain_raw(raw) }?;
    is_kind_of(&val, class!(NSString))
        .then(|| unsafe { NSString::read_ptr(val.as_ptr().cast_const()) })
}

fn apply_and_count_row_changes(ctx: &Rc<Context>, nodes: Vec<(NodeId, Node)>) -> usize {
    let mut diff = MacEventDiff::new();
    ctx.write_tree().apply_update(
        TreeUpdate {
            nodes,
            tree: None,
            tree_id: TreeId::ROOT,
            focus: NodeId(0),
            kind: UpdateKind::Incremental,
        },
        &mut diff,
    );
    diff.into_vec()
        .into_iter()
        .filter(|ev| {
            matches!(
                ev,
                QueuedEvent::Generic {
                    node_id: NodeId(1),
                    notification: MacNotificationKind::RowCountChanged,
                }
            )
        })
        .count()
}

#[test]
fn virtual_listbox_keeps_logical_indices_while_window_slides_down_and_up() {
    const TOTAL: usize = 300;
    let mut root = Node::new(Role::Window);
    root.set_children(vec![NodeId(1)]);
    root.set_bounds(Rect { x0: 0.0, y0: 0.0, x1: 300.0, y1: 300.0 });
    root.set_clips_children();
    let mut initial = vec![(NodeId(0), root)];
    initial.extend(listbox_window_nodes(TOTAL, 0..18));
    let ctx = make_context(initial);

    let list = ctx.get_or_create_platform_node(NodeId(1));
    let rows_key = ns_string!("AXRows");
    let children_key = ns_string!("AXChildren");
    let pos_key = ns_string!("AXARIAPosInSet");
    let set_key = ns_string!("AXARIASetSize");

    assert!(allowed(&list, sel!(accessibilityRowCount)));
    assert!(allowed(&list, sel!(accessibilityAttributeNames)));
    assert!(allowed(&list, sel!(accessibilityAttributeValue:)));
    assert!(allowed(&list, sel!(accessibilityArrayAttributeCount:)));
    assert!(allowed(&list, sel!(accessibilityArrayAttributeValues:index:maxCount:)));
    assert!(allowed(&list, sel!(accessibilityIndexOfChild:)));
    assert_eq!(ax_row_count(&list), TOTAL as NSInteger);
    assert_eq!(ax_attr_isize(&list, set_key), Some(TOTAL as NSInteger));
    assert_eq!(ax_attr_isize(&list, pos_key), None);
    assert!(ax_attr_names(&list).iter().any(|n| n == "AXARIASetSize"));
    assert_eq!(ax_array_count(&list, ns_string!("AXVisibleRows")), 10);

    // Simulate VoiceOver stepping k = 0..=60 (Down) and 59..=40 (Up) while the 26-row
    // mounted window slides after each AXScrollToVisible (8 overscan above, 10 visible, 8 below).
    let steps: Vec<usize> = (0..=60).chain((40..60).rev()).collect();
    let mut mounted = 0..18usize;
    for k in steps {
        let expected = format!("Row {}", k + 1);
        assert_eq!(ax_array_count(&list, rows_key), TOTAL);
        assert_eq!(ax_array_count(&list, children_key), TOTAL);

        let all_rows = ax_rows(&list);
        assert_eq!(all_rows.count(), TOTAL);
        let from_all = all_rows.object_at_index(k).expect("row at logical slot");
        assert_eq!(ax_value_str(&from_all).as_deref(), Some(expected.as_str()));

        let from_rows_slice = ax_array_values(&list, rows_key, k, 1);
        assert_eq!(from_rows_slice.count(), 1);
        assert_eq!(
            ax_value_str(&from_rows_slice.object_at_index(0).unwrap()).as_deref(),
            Some(expected.as_str())
        );

        let from_children_slice = ax_array_values(&list, children_key, k, 1);
        assert_eq!(from_children_slice.count(), 1);
        assert_eq!(
            ax_value_str(&from_children_slice.object_at_index(0).unwrap()).as_deref(),
            Some(expected.as_str())
        );

        let row = ctx.get_or_create_platform_node(row_id(k));
        assert!(allowed(&row, sel!(accessibilityIndex)));
        assert_eq!(ax_index(&row), k as NSInteger);
        assert_eq!(ax_index_of_child(&list, row.as_objc_ptr().cast_const()), k);
        assert_eq!(ax_attr_isize(&row, pos_key), Some((k + 1) as NSInteger));
        assert_eq!(ax_attr_isize(&row, set_key), Some(TOTAL as NSInteger));

        // Direct AXChildren stays restricted to the real mounted rows (no placeholders).
        assert_eq!(ax_children(&list).count(), mounted.len());

        // Slide the mounted window to mirror scrolling row k into view.
        let next_start = k.saturating_sub(17);
        let next_end = (next_start + 26).min(TOTAL).max((k + 9).min(TOTAL));
        let next_mounted = next_start..next_end;
        if next_mounted != mounted {
            let changes = apply_and_count_row_changes(&ctx, listbox_window_nodes(TOTAL, next_mounted.clone()));
            assert_eq!(changes, 0, "scrolling at constant logical count must not emit AXRowCountChanged");
            mounted = next_mounted;
        }
    }

    // Unmounted and out-of-bounds queries return empty arrays; placeholders share one instance.
    assert_eq!(ax_array_values(&list, rows_key, 299, 1).count(), 0);
    assert_eq!(ax_array_values(&list, rows_key, TOTAL, 1).count(), 0);
    assert_eq!(ax_array_values(&list, rows_key, 40, 0).count(), 0);
    let all_rows = ax_rows(&list);
    let p0 = all_rows.object_at_index(0).unwrap();
    let p_last = all_rows.object_at_index(TOTAL - 1).unwrap();
    assert!(ptr::eq(p0.as_ptr(), p_last.as_ptr()));
    assert!(!ax_is_element(&p0));

    // A partial slice overlapping the mounted window keeps exact relative offsets.
    let start = mounted.start.saturating_sub(3);
    let partial = ax_array_values(&list, rows_key, start, 6);
    assert_eq!(partial.count(), 6);
    assert!(!ax_is_element(&partial.object_at_index(0).unwrap()));
    let first_real = partial.object_at_index(mounted.start - start).unwrap();
    assert_eq!(
        ax_value_str(&first_real).as_deref(),
        Some(format!("Row {}", mounted.start + 1).as_str())
    );

    // Growing the logical count emits AXRowCountChanged once.
    let changes = apply_and_count_row_changes(&ctx, listbox_window_nodes(TOTAL + 5, mounted));
    assert_eq!(changes, 1);
    assert_eq!(ax_row_count(&list), (TOTAL + 5) as NSInteger);
    assert_eq!(
        unsafe { NSString::read_ptr(MacNotificationKind::RowCountChanged.as_ns_notification()) },
        "AXRowCountChanged"
    );
}

#[test]
fn huge_virtual_listbox_caps_full_ax_rows_while_keeping_ranged_lookup_exact() {
    const TOTAL: usize = 100_000;
    let mounted = 50_000..50_026;
    let mut root = Node::new(Role::Window);
    root.set_children(vec![NodeId(1)]);
    let mut nodes = vec![(NodeId(0), root)];
    nodes.extend(listbox_window_nodes(TOTAL, mounted.clone()));
    let ctx = make_context(nodes);

    let list = ctx.get_or_create_platform_node(NodeId(1));
    let rows_key = ns_string!("AXRows");
    assert_eq!(ax_row_count(&list), TOTAL as NSInteger);
    assert_eq!(ax_array_count(&list, rows_key), TOTAL);
    assert_eq!(ax_rows(&list).count(), mounted.len());

    let hit = ax_array_values(&list, rows_key, 50_010, 1);
    assert_eq!(hit.count(), 1);
    assert_eq!(ax_value_str(&hit.object_at_index(0).unwrap()).as_deref(), Some("Row 50011"));
    assert_eq!(ax_array_values(&list, rows_key, 0, 1).count(), 0);
}

#[test]
fn set_size_and_row_index_respect_plain_lists_full_mounts_trees_and_tables() {
    let mut root = Node::new(Role::Window);
    root.set_children(vec![NodeId(10), NodeId(20), NodeId(30), NodeId(40)]);

    // Plain ListBox without explicit position_in_set / size_of_set.
    let mut plain = Node::new(Role::ListBox);
    plain.set_children(vec![NodeId(11), NodeId(12)]);
    let mut p0 = Node::new(Role::ListBoxOption);
    p0.set_label("Alpha");
    let mut p1 = Node::new(Role::ListBoxOption);
    p1.set_label("Beta");

    // Fully mounted ListBox (size_of_set == mounted.len()).
    let mut full = Node::new(Role::ListBox);
    full.set_size_of_set(2);
    full.set_children(vec![NodeId(21), NodeId(22)]);
    let mut f0 = Node::new(Role::ListBoxOption);
    f0.set_position_in_set(0);
    let mut f1 = Node::new(Role::ListBoxOption);
    f1.set_position_in_set(1);

    // Flat Tree with levelled TreeItems: item-first AXARIASetSize, preorder AXIndex, no AXRowCount.
    let mut tree = Node::new(Role::Tree);
    tree.set_size_of_set(2);
    tree.set_children(vec![NodeId(31), NodeId(32)]);
    let mut t0 = Node::new(Role::TreeItem);
    t0.set_level(0);
    t0.set_position_in_set(0);
    t0.set_size_of_set(2);
    let mut t1 = Node::new(Role::TreeItem);
    t1.set_level(1);
    t1.set_position_in_set(2);
    t1.set_size_of_set(5);

    // Virtual Table with explicit row_count and row_index.
    let mut table = Node::new(Role::Table);
    table.set_row_count(100);
    table.set_children(vec![NodeId(41), NodeId(42)]);
    let mut r40 = Node::new(Role::Row);
    r40.set_row_index(40);
    let mut r41 = Node::new(Role::Row);
    r41.set_row_index(41);

    let ctx = make_context(vec![
        (NodeId(0), root),
        (NodeId(10), plain),
        (NodeId(11), p0),
        (NodeId(12), p1),
        (NodeId(20), full),
        (NodeId(21), f0),
        (NodeId(22), f1),
        (NodeId(30), tree),
        (NodeId(31), t0),
        (NodeId(32), t1),
        (NodeId(40), table),
        (NodeId(41), r40),
        (NodeId(42), r41),
    ]);

    let pos_key = ns_string!("AXARIAPosInSet");
    let set_key = ns_string!("AXARIASetSize");
    let rows_key = ns_string!("AXRows");

    let plain_n = ctx.get_or_create_platform_node(NodeId(10));
    let p0_n = ctx.get_or_create_platform_node(NodeId(11));
    let p1_n = ctx.get_or_create_platform_node(NodeId(12));
    assert!(!allowed(&plain_n, sel!(accessibilityRowCount)));
    assert!(!allowed(&plain_n, sel!(accessibilityAttributeValue:)));
    assert!(!allowed(&p0_n, sel!(accessibilityAttributeValue:)));
    assert_eq!(ax_index(&p0_n), 0);
    assert_eq!(ax_index(&p1_n), 1);
    assert_eq!(ax_array_count(&plain_n, rows_key), 2);
    assert_eq!(ax_array_values(&plain_n, rows_key, 1, 1).count(), 1);
    assert_eq!(ax_index_of_child(&plain_n, p1_n.as_objc_ptr().cast_const()), 1);
    assert_eq!(ax_index_of_child(&plain_n, ptr::null()), NSNotFound as NSUInteger);

    let full_n = ctx.get_or_create_platform_node(NodeId(20));
    assert_eq!(ax_row_count(&full_n), 2);
    assert_eq!(ax_rows(&full_n).count(), 2);
    assert!(ax_is_element(&ax_rows(&full_n).object_at_index(0).unwrap()));
    assert!(ax_is_element(&ax_rows(&full_n).object_at_index(1).unwrap()));

    let tree_n = ctx.get_or_create_platform_node(NodeId(30));
    let t1_n = ctx.get_or_create_platform_node(NodeId(32));
    assert!(!allowed(&tree_n, sel!(accessibilityRowCount)));
    assert_eq!(ax_attr_isize(&t1_n, pos_key), Some(3));
    assert_eq!(ax_attr_isize(&t1_n, set_key), Some(5));
    assert_eq!(ax_index(&t1_n), 1, "levelled TreeItem keeps flat preorder AXIndex");

    let table_n = ctx.get_or_create_platform_node(NodeId(40));
    let r41_n = ctx.get_or_create_platform_node(NodeId(42));
    assert_eq!(ax_row_count(&table_n), 100);
    assert_eq!(ax_rows(&table_n).count(), 100);
    let at_41 = ax_rows(&table_n).object_at_index(41).unwrap();
    assert!(ptr::eq(at_41.as_ptr(), r41_n.as_objc_ptr()));
    assert_eq!(ax_index_of_child(&table_n, r41_n.as_objc_ptr().cast_const()), 41);
    assert_eq!(
        ax_index_of_child(&table_n, p0_n.as_objc_ptr().cast_const()),
        NSNotFound as NSUInteger
    );
}
