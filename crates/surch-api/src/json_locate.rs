//! Locations of object members in a raw JSON body, as Jackson reports
//! them in ES 8.6.1 parse errors (`[line:col]`, both 1-based, at the start
//! of the member's value token). ES hands the UTF-8 body bytes to Jackson's
//! `UTF8StreamJsonParser`: columns count bytes, and `\r`, `\n` and
//! `\r\n` each end one line.
//!
//! Only used once a request is already refused, to word the error as ES
//! does: the hot path never scans the body twice.

/// The token type name ES prints for a value (`XContentParser.Token`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind {
    StartObject,
    StartArray,
    String,
    Number,
    Boolean,
    Null,
}

impl TokenKind {
    pub(crate) fn es_name(self) -> &'static str {
        match self {
            TokenKind::StartObject => "START_OBJECT",
            TokenKind::StartArray => "START_ARRAY",
            TokenKind::String => "VALUE_STRING",
            TokenKind::Number => "VALUE_NUMBER",
            TokenKind::Boolean => "VALUE_BOOLEAN",
            TokenKind::Null => "VALUE_NULL",
        }
    }

    pub(crate) fn is_scalar(self) -> bool {
        !matches!(self, TokenKind::StartObject | TokenKind::StartArray)
    }
}

/// One object member, in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Member {
    /// Object nesting of the member: 1 for a key of the root object.
    pub depth: usize,
    /// Key under which the enclosing object sits (through arrays), `None`
    /// for the root object.
    pub parent_key: Option<String>,
    pub key: String,
    /// ObjectParser reports unknown fields at the name, before reading the value.
    pub key_location: (usize, usize),
    pub kind: TokenKind,
    pub line: usize,
    pub col: usize,
}

/// Every object member of `body`, in document order; `None` when the body
/// is not well-formed JSON.
pub(crate) fn members(body: &str) -> Option<Vec<Member>> {
    let mut scanner = Scanner {
        chars: body.chars().collect(),
        at: 0,
        line: 1,
        col: 1,
        out: Vec::new(),
    };
    scanner.skip_ws();
    scanner.value(0, None)?;
    scanner.skip_ws();
    (scanner.at == scanner.chars.len()).then_some(scanner.out)
}

struct Scanner {
    chars: Vec<char>,
    at: usize,
    line: usize,
    col: usize,
    out: Vec<Member>,
}

impl Scanner {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        match c {
            '\r' => {
                self.line += 1;
                self.col = 1;
                if self.peek() == Some('\n') {
                    self.at += 1;
                }
            }
            '\n' => {
                self.line += 1;
                self.col = 1;
            }
            _ => self.col += c.len_utf8(),
        }
        Some(c)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.bump();
        }
    }

    fn kind(&self) -> Option<TokenKind> {
        Some(match self.peek()? {
            '{' => TokenKind::StartObject,
            '[' => TokenKind::StartArray,
            '"' => TokenKind::String,
            't' | 'f' => TokenKind::Boolean,
            'n' => TokenKind::Null,
            '-' | '0'..='9' => TokenKind::Number,
            _ => return None,
        })
    }

    /// One value; `depth` is the object nesting of the value itself and
    /// `key` the member key it is the value of (kept through arrays).
    fn value(&mut self, depth: usize, key: Option<&str>) -> Option<()> {
        match self.kind()? {
            TokenKind::StartObject => self.object(depth + 1, key),
            TokenKind::StartArray => {
                self.bump();
                self.skip_ws();
                if self.peek() == Some(']') {
                    self.bump();
                    return Some(());
                }
                loop {
                    self.value(depth, key)?;
                    self.skip_ws();
                    match self.bump()? {
                        ',' => self.skip_ws(),
                        ']' => return Some(()),
                        _ => return None,
                    }
                }
            }
            TokenKind::String => self.string().map(drop),
            _ => {
                while matches!(
                    self.peek(),
                    Some('a'..='z' | '0'..='9' | '-' | '+' | '.' | 'E')
                ) {
                    self.bump();
                }
                Some(())
            }
        }
    }

    fn object(&mut self, depth: usize, parent_key: Option<&str>) -> Option<()> {
        self.bump();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.bump();
            return Some(());
        }
        loop {
            let key_location = (self.line, self.col);
            let key = self.string()?;
            self.skip_ws();
            (self.bump()? == ':').then_some(())?;
            self.skip_ws();
            self.out.push(Member {
                depth,
                parent_key: parent_key.map(str::to_owned),
                key: key.clone(),
                key_location,
                kind: self.kind()?,
                line: self.line,
                col: self.col,
            });
            self.value(depth, Some(&key))?;
            self.skip_ws();
            match self.bump()? {
                ',' => self.skip_ws(),
                '}' => return Some(()),
                _ => return None,
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        (self.bump()? == '"').then_some(())?;
        let start = self.at;
        loop {
            match self.bump()? {
                '"' => break,
                '\\' => {
                    self.bump()?;
                }
                _ => {}
            }
        }
        let raw: String = self.chars[start..self.at - 1].iter().collect();
        if raw.contains('\\') {
            serde_json::from_str(&format!("\"{raw}\"")).ok()
        } else {
            Some(raw)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locates_values_as_jackson_does() {
        // es-oracle pass 6: `sizes` is reported at [1:35], the bool
        // `must` string at [1:26], the `matchx` object at [1:20].
        let top = members(r#"{"query":{"match_all":{}},"sizes":5}"#).unwrap();
        let sizes = top.iter().find(|m| m.key == "sizes").unwrap();
        assert_eq!(
            (sizes.depth, sizes.kind, sizes.line, sizes.col),
            (1, TokenKind::Number, 1, 35)
        );
        let bool_must = members(r#"{"query":{"bool":{"must":"DUPONT"}}}"#).unwrap();
        let must = bool_must.iter().find(|m| m.key == "must").unwrap();
        assert_eq!(must.parent_key.as_deref(), Some("bool"));
        assert_eq!((must.kind, must.line, must.col), (TokenKind::String, 1, 26));
        let matchx = members(r#"{"query":{"matchx":{"NOM":"DUPONT"}}}"#).unwrap();
        let matchx = matchx.iter().find(|m| m.key == "matchx").unwrap();
        assert_eq!((matchx.depth, matchx.line, matchx.col), (2, 1, 20));
        // Lines, arrays and escapes.
        let nested = members("{\n  \"a\\\"b\": [{\"bool\": {\"filter\": 3}}]\n}").unwrap();
        let filter = nested.iter().find(|m| m.key == "filter").unwrap();
        assert_eq!(filter.parent_key.as_deref(), Some("bool"));
        assert_eq!((filter.depth, filter.line, filter.col), (3, 2, 32));
        assert_eq!(nested[0].key, "a\"b");
        assert!(members("{\"a\":").is_none());
        // Bytes, not characters; CR, LF and CRLF end one line each.
        let accents = members("{\"é\":1,\"x\":2}").unwrap();
        assert_eq!((accents[1].line, accents[1].col), (1, 13));
        let breaks = members("{\r\n\"a\":1,\r\"b\":2,\n\"c\":3}").unwrap();
        let lines: Vec<(usize, usize)> = breaks.iter().map(|m| (m.line, m.col)).collect();
        assert_eq!(lines, vec![(2, 5), (3, 5), (4, 5)]);
    }
}
