#[path = "../src/history_search.rs"]
mod search;

#[test]
fn finds_case_insensitively_without_moving_unicode_highlights() {
    let text = "İstanbul 🦀 ΣΟΣ · CRAB crab · CAFÉ cafe";
    for (query, expected) in [
        ("i", vec!["İ"]),
        ("🦀 σος", vec!["🦀 ΣΟΣ"]),
        ("crab", vec!["CRAB", "crab"]),
        ("café", vec!["CAFÉ"]),
        ("none", vec![]),
        ("", vec![]),
    ] {
        let actual: Vec<_> = search::matches(text, query)
            .into_iter()
            .map(|range| &text[range])
            .collect();
        assert_eq!(actual, expected, "{query}");
    }
    // The deployed panel counts every match, so a large retained history must
    // not silently stop at an internal cap.
    let text = "a".repeat(50_000);
    assert_eq!(search::matches(&text, "A").len(), 50_000);
    assert_eq!(search::matches("aaaaa", "aa"), vec![0..2, 2..4]);
}
