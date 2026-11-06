use nekonetease_ui::SocialEventRow;

use super::{append_page, empty_rows, replace_rows, rows_of};

fn row(id: &str) -> SocialEventRow {
    SocialEventRow { id: id.into(), ..Default::default() }
}

#[test]
fn append_unique_drops_a_repeat() {
    let model = empty_rows::<SocialEventRow>();
    replace_rows(&model, vec![row("1"), row("2")]);
    let added = append_page(&model, vec![row("2"), row("3")], |row| row.id.to_string());
    let existing = rows_of(&model);
    assert_eq!(added, 1);
    assert_eq!(existing.len(), 3);
    assert_eq!(existing[2].id, "3");
}

#[test]
fn append_unique_reports_a_page_of_repeats() {
    let model = empty_rows::<SocialEventRow>();
    replace_rows(&model, vec![row("1")]);
    let added = append_page(&model, vec![row("1")], |row| row.id.to_string());
    assert_eq!(added, 0, "the paging footer reads this as the end of the list");
}

#[test]
fn rows_replace_in_the_model_the_surface_holds() {
    let model = empty_rows::<SocialEventRow>();
    replace_rows(&model, vec![row("1"), row("2")]);
    assert_eq!(rows_of(&model).len(), 2);
    replace_rows(&model, vec![row("3")]);
    let rows = rows_of(&model);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "3");
}

#[test]
fn a_later_page_preserves_existing_rows_and_deduplicates_the_whole_page() {
    let model = empty_rows::<SocialEventRow>();
    replace_rows(&model, vec![row("4294967297"), row("2")]);
    let same_model = model.clone();

    let added =
        append_page(&model, vec![row("2"), row("3"), row("3"), row("4")], |row| row.id.to_string());

    assert_eq!(added, 2);
    assert_eq!(
        rows_of(&same_model).iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["4294967297", "2", "3", "4"]
    );
}

#[test]
fn a_repeated_page_leaves_the_existing_model_untouched() {
    let model = empty_rows::<SocialEventRow>();
    replace_rows(&model, vec![row("1")]);

    let added = append_page(&model, vec![row("1"), row("1")], |row| row.id.to_string());

    assert_eq!(added, 0);
    assert_eq!(rows_of(&model).iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["1"]);
}
