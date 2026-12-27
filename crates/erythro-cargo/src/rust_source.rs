//! Lightweight Rust lexer shared by target selection and harness discovery.
//! Skip comments and whitespace, retaining opaque literals and one-based line numbers.

pub(crate) fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn token_len(s: &str) -> usize {
    if s.starts_with("//") {
        return s.find('\n').unwrap_or(s.len());
    }
    if s.starts_with("/*") {
        let (mut depth, mut i) = (1, 2);
        while let Some(pair) = s.as_bytes().get(i..i + 2) {
            match pair {
                b"/*" => depth += 1,
                b"*/" => depth -= 1,
                _ => {
                    i += 1;
                    continue;
                }
            }
            i += 2;
            if depth == 0 {
                return i;
            }
        }
        return s.len();
    }
    let literal = s.strip_prefix(['b', 'c']).unwrap_or(s);
    if let Some(raw) = literal.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        if let Some(body) = raw[hashes..].strip_prefix('"') {
            let end = format!("\"{}", &raw[..hashes]);
            return body
                .find(&end)
                .map_or(s.len(), |i| s.len() - body.len() + i + end.len());
        }
    }
    if let Some(quote @ ('"' | '\'')) = literal.chars().next() {
        let body = &literal[1..];
        // A lifetime or label has no closing apostrophe.
        if quote == '\'' && body.starts_with(ident) && body.chars().nth(1) != Some('\'') {
            return s.len() - body.trim_start_matches(ident).len();
        }
        let mut chars = body.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == quote {
                return s.len() - body.len() + i + 1;
            }
            if c == '\\' {
                chars.next();
            }
        }
        return s.len();
    }
    if s.starts_with("::") {
        2
    } else if s.starts_with(ident) {
        s.len() - s.trim_start_matches(ident).len()
    } else {
        s.chars().next().unwrap().len_utf8()
    }
}

pub(crate) fn tokens(mut src: &str) -> impl Iterator<Item = (&str, u32)> {
    let mut line = 1;
    std::iter::from_fn(move || {
        while !src.is_empty() {
            let (word, rest) = src.split_at(token_len(src));
            src = rest;
            let start = line;
            line += word.bytes().filter(|b| *b == b'\n').count() as u32;
            if !word.starts_with(char::is_whitespace)
                && !word.starts_with("//")
                && !word.starts_with("/*")
            {
                return Some((word, start));
            }
        }
        None
    })
}
