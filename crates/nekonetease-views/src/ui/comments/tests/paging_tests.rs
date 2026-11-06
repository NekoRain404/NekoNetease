use nekonetease_ui::CommentRow;

use super::paging::{advance_offset, append_unique, sort_changed};

fn row(id: &str) -> CommentRow {
    CommentRow { remote_id: id.into(), ..Default::default() }
}

#[test]
fn a_page_appends_what_it_does_not_already_hold() {
    let mut rows = vec![row("1"), row("2")];
    let added = append_unique(&mut rows, vec![row("2"), row("3")]);

    assert_eq!(added, 1);
    let ids: Vec<&str> = rows.iter().map(|row| row.remote_id.as_str()).collect();
    assert_eq!(ids, ["1", "2", "3"]);
}

#[test]
fn a_row_without_a_server_id_is_never_merged_away() {
    let mut rows = Vec::new();
    append_unique(&mut rows, vec![row(""), row("")]);
    assert_eq!(rows.len(), 2);
}

#[test]
fn the_cursor_moves_by_what_the_server_returned() {
    assert_eq!(advance_offset(0, 20), 20);
    assert_eq!(advance_offset(40, 7), 47);
    assert_eq!(advance_offset(i32::MAX, 5), i32::MAX);
}

#[test]
fn a_returned_page_shorter_than_the_request_does_not_skip_rows() {
    // A hot page can come back with twelve rows where twenty were asked for; advancing by the
    // request would step over the eight the server will still answer.
    assert_eq!(advance_offset(20, 12), 32);
}

#[test]
fn only_a_real_ordering_move_counts_as_a_switch() {
    assert!(!sort_changed(true, true));
    assert!(!sort_changed(false, false));
    assert!(sort_changed(true, false));
    assert!(sort_changed(false, true));
}

#[test]
fn reply_pages_preserve_boundary_rows_and_follow_exact_server_cursors() {
    use super::paging::replies_have_more;
    use nekonetease_core::entities::comment::{CommentPage, ThreadComment};
    let mut rows = Vec::new();
    let mut cursor = -1;
    // The overlapping row at each boundary is deduplicated without changing time by 1 ms.
    for (ids, next, more) in [
        (["1", "2"], 1_700_000_000_000, true),
        (["2", "3"], 1_700_000_000_001, true),
        (["3", "4"], 1_700_000_000_002, false),
    ] {
        let page = CommentPage {
            comments: vec![ThreadComment::default(), ThreadComment::default()],
            next_cursor: Some(next),
            more,
            ..Default::default()
        };
        append_unique(&mut rows, ids.into_iter().map(row).collect());
        assert_eq!(replies_have_more(&page, cursor), more);
        cursor = next;
    }
    assert_eq!(
        rows.iter().map(|row| row.remote_id.as_str()).collect::<Vec<_>>(),
        ["1", "2", "3", "4"]
    );
    let repeated = CommentPage {
        comments: vec![ThreadComment::default()],
        next_cursor: Some(cursor),
        more: true,
        ..Default::default()
    };
    assert!(!replies_have_more(&repeated, cursor));
}
