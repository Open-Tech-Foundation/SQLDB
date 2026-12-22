//! Makes a failing case small, by removing what it fails without.

/// Removes items while `fails` still says yes. `tries` bounds the calls.
pub fn items<T: Clone>(
    mut items: Vec<T>,
    tries: &mut usize,
    fails: &mut dyn FnMut(&[T]) -> bool,
) -> Vec<T> {
    let mut size = items.len().div_ceil(2);
    while size > 0 {
        let mut from = 0;
        let mut removed = false;
        while from < items.len() {
            if *tries == 0 {
                return items;
            }
            *tries -= 1;
            let to = (from + size).min(items.len());
            let mut fewer = items.clone();
            fewer.drain(from..to);
            if fails(&fewer) {
                items = fewer;
                removed = true;
            } else {
                from = to;
            }
        }
        if size == 1 && !removed {
            break;
        }
        size = if removed && size == 1 { 1 } else { size / 2 };
    }
    items
}

/// Makes a case small: first fewer statements, then shorter ones.
pub fn case(
    statements: Vec<String>,
    mut tries: usize,
    fails: &mut dyn FnMut(&[String]) -> bool,
) -> Vec<String> {
    let mut statements = items(statements, &mut tries, fails);
    // From the last, which is where it fails.
    for index in (0..statements.len()).rev() {
        let mut attempt = |tokens: &[String]| {
            let mut changed = statements.clone();
            changed[index] = tokens.join(" ");
            fails(&changed)
        };
        let mut words = tokens(&statements[index]);
        words = groups(words, &mut tries, &mut attempt);
        words = items(words, &mut tries, &mut attempt);
        words = groups(words, &mut tries, &mut attempt);
        statements[index] = words.join(" ");
    }
    // Some are empty by now.
    items(statements, &mut tries, fails)
}

/// Removes whole `( … )` groups, or only their brackets, or puts `1` instead.
fn groups(
    words: Vec<String>,
    tries: &mut usize,
    fails: &mut dyn FnMut(&[String]) -> bool,
) -> Vec<String> {
    let mut at = 0;
    while at < words.len() {
        let end = closing(&words, at);
        if let Some(end) = end {
            let inside = words[at + 1..end].to_vec();
            for instead in [Vec::new(), vec!["1".to_owned()], inside] {
                // A function goes along with its arguments.
                for start in [at.saturating_sub(1), at] {
                    if *tries == 0 {
                        return words;
                    }
                    *tries -= 1;
                    let mut fewer = words.clone();
                    fewer.splice(start..=end, instead.iter().cloned());
                    if fewer.len() < words.len() && fails(&fewer) {
                        // Each step is shorter than the last, so this ends.
                        return groups(fewer, tries, fails);
                    }
                }
            }
        }
        at += 1;
    }
    words
}

fn closing(words: &[String], open: usize) -> Option<usize> {
    if words[open] != "(" {
        return None;
    }
    let mut depth = 0_usize;
    for (index, word) in words.iter().enumerate().skip(open) {
        match word.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(index);
        }
    }
    None
}

/// Splits SQL into words, numbers, strings and signs.
#[must_use]
pub fn tokens(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut found: Vec<String> = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let first = chars[at];
        let mut end = at + 1;
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
        if first.is_whitespace() {
            at = end;
            continue;
        }
        let blob = matches!(first, 'x' | 'X') && chars.get(end) == Some(&'\'');
        if matches!(first, '\'' | '"') || blob {
            let quote = if blob { '\'' } else { first };
            end += usize::from(blob);
            while end < chars.len() {
                end += 1;
                if chars[end - 1] == quote {
                    if chars.get(end) != Some(&quote) {
                        break;
                    }
                    end += 1;
                }
            }
        } else if word(first) {
            while chars.get(end).is_some_and(|c| word(*c)) {
                end += 1;
            }
        } else if let Some(next) = chars.get(end) {
            let pair = [first, *next].iter().collect::<String>();
            if ["||", "<>", "<=", ">=", "<<", ">>", "==", "!=", "->"].contains(&pair.as_str()) {
                end += 1;
            }
        }
        found.push(chars[at..end].iter().collect());
        at = end;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_removed_until_none_can_be() {
        let mut fails = |kept: &[i32]| kept.contains(&3) && kept.contains(&17);
        let small = items((0..40).collect(), &mut 1000, &mut fails);
        assert_eq!(small, [3, 17]);
    }

    #[test]
    fn a_case_loses_statements_and_words() {
        let case_in: Vec<String> = [
            "CREATE TABLE t(a, b)",
            "SELECT 1",
            "SELECT a, max(b + (2 * 3)) FROM t WHERE a = 'x y' ORDER BY 1",
        ]
        .map(str::to_owned)
        .to_vec();
        let mut fails = |kept: &[String]| kept.last().is_some_and(|sql| sql.contains("max"));
        assert_eq!(case(case_in, 1000, &mut fails), ["max"]);
    }

    #[test]
    fn it_stops_when_out_of_tries() {
        let mut calls = 0;
        let mut fails = |_: &[i32]| {
            calls += 1;
            false
        };
        items((0..100).collect(), &mut 5, &mut fails);
        assert_eq!(calls, 5);
    }

    #[test]
    fn strings_and_operators_stay_whole() {
        assert_eq!(
            tokens("SELECT x'61'||'it''s', \"a b\" <> t.c"),
            [
                "SELECT", "x'61'", "||", "'it''s'", ",", "\"a b\"", "<>", "t.c"
            ]
        );
    }
}
