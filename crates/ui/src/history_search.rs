use std::ops::Range;

pub(super) fn matches(text: &str, query: &str) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let source = text.to_lowercase();
    let needle = query.to_lowercase();
    let found = source.match_indices(&needle);
    if text.is_ascii() {
        return found.map(|(start, m)| start..start + m.len()).collect();
    }
    // Lowercasing can change byte lengths (İ -> i + combining dot). Walk
    // both strings in order so every highlight lands on original boundaries.
    let mut chars = text.char_indices().scan(0, |folded_end, (start, ch)| {
        *folded_end += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
        Some((*folded_end, start..start + ch.len_utf8()))
    });
    let mut current = (0, 0..0);
    found
        .map(|(start, m)| {
            while current.0 <= start {
                current = chars.next().expect("lowercase start maps to source");
            }
            let original_start = current.1.start;
            while current.0 < start + m.len() {
                current = chars.next().expect("lowercase end maps to source");
            }
            original_start..current.1.end
        })
        .collect()
}
