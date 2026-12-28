/// Extract the reference's independently copyable YAML documents. Keep
/// their source text intact so the loader sees the same scalar styles as a
/// reader copying a fragment, rather than a round trip through YAML values.
pub fn reference_fragments(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("#> "))
        .collect::<Vec<_>>()
        .join("\n")
        .split("\n---\n")
        .map(str::to_owned)
        .collect()
}
