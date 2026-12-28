/// Extract the reference's independently copyable YAML documents. Keep
/// their source text and line endings intact for the production loader.
pub fn reference_fragments(text: &str) -> Vec<String> {
    let mut fragments = Vec::new();
    let mut current = String::new();
    for line in text
        .split_inclusive('\n')
        .filter_map(|line| line.strip_prefix("#> "))
    {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            fragments.push(std::mem::take(&mut current));
        } else {
            current.push_str(line);
        }
    }
    fragments.push(current);
    fragments
}

#[cfg(test)]
mod tests {
    #[test]
    fn final_literal_scalars_keep_their_line_endings() {
        let fragments = super::reference_fragments(
            "#> prompt: |\n#>   Rust\n#> ---\r\n#> prompt: |\r\n#>   YAML\r\n",
        );
        assert_eq!(
            fragments,
            ["prompt: |\n  Rust\n", "prompt: |\r\n  YAML\r\n"]
        );
        for (fragment, expected) in fragments.iter().zip(["Rust\n", "YAML\n"]) {
            let value: serde_yaml::Value = serde_yaml::from_str(fragment).unwrap();
            assert_eq!(value["prompt"].as_str(), Some(expected));
        }
    }
}
