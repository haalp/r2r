use std::collections::BTreeMap;

macro_rules! bump {
    ($map:expr, $key:expr) => {
        *$map.entry($key).or_insert(0usize) += 1
    };
}

pub fn normalize(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphabetic())
        .collect::<String>()
        .to_lowercase()
}

pub fn count(text: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for word in text.split_whitespace() {
        let word = normalize(word);
        if !word.is_empty() {
            bump!(counts, word);
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_words() {
        let counts = count("a b A");
        assert_eq!(counts["a"], 2);
    }
}
