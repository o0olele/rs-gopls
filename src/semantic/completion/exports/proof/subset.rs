//! Recognize a closed subset of Go syntax. Failure leaves the original bytes
//! in the parser input. Whitespace containing a newline is never discarded
//! after a token that can end an element, a field or a parameter.
use super::{AtomicBool, Token, Tokens, is_keyword};

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(in crate::semantic::completion::exports) enum Form {
    Struct,
    Interface,
    Literal,
}

impl Form {
    pub(super) fn node_kind(self) -> &'static str {
        match self {
            Self::Struct => "field_declaration_list",
            Self::Interface => "interface_type",
            Self::Literal => "literal_value",
        }
    }
}

// Go's grammar inserts a semicolon after a value at a newline. Some parser
// versions accept the missing comma, so reject this particular error directly.
pub(in crate::semantic::completion::exports) fn body_end(
    text: &str,
    start: usize,
    form: Form,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<usize>, ()> {
    let mut tokens = Tokens::cancellable(text, cancelled);
    tokens.advance_to(start);
    let mut cursor = Cursor {
        head: Token::Invalid,
        tokens,
        missing_comma: false,
    };
    cursor.bump();
    let accepted = cursor.members(form, 0);
    if cursor.missing_comma {
        return Err(());
    }
    // Tree-sitter treats a block comment as an extra even when Go's lexer
    // emits a newline. Keep the original bytes for its recovery decision.
    if !accepted || cursor.tokens.multiline_comment {
        return Ok(None);
    }
    let Token::Punct(b'}', close) = cursor.head else {
        return Ok(None);
    };
    // The shared tokenizer accepts all non-ASCII word bytes and hides comments.
    // Leave Unicode, embedded BOMs, NUL and nontrivial escapes to Tree-sitter.
    let body = &text[start..close];
    Ok((body.is_ascii() && !body.contains('\0')).then_some(close))
}

struct Cursor<'a> {
    head: Token<'a>,
    tokens: Tokens<'a>,
    missing_comma: bool,
}

fn decimal(s: &str) -> bool {
    s == "0" || (!s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()))
}

fn ident(s: &str) -> bool {
    let b = s.as_bytes()[0];
    (b.is_ascii_alphabetic() || b == b'_') && !is_keyword(s)
}

fn simple_literal(s: &str, tag: bool) -> bool {
    match s.as_bytes()[0] {
        96 => true, // raw string
        b'"' => !s.contains('\\'),
        b'\'' => !tag && s.len() == 3 && s.as_bytes()[1] != b'\\',
        _ => false,
    }
}

impl Cursor<'_> {
    fn bump(&mut self) {
        self.head = self.tokens.next().unwrap_or(Token::Invalid);
    }

    fn lines(&mut self) {
        while matches!(self.head, Token::Newline) {
            self.bump();
        }
    }

    fn at(&self, byte: u8) -> bool {
        matches!(self.head, Token::Punct(b, _) if byte == b)
    }

    fn eat(&mut self, byte: u8) -> bool {
        if !self.at(byte) {
            return false;
        }
        self.bump();
        true
    }

    fn name(&mut self) -> bool {
        if !matches!(self.head, Token::Word(s) if ident(s)) {
            return false;
        }
        self.bump();
        true
    }

    // Leave the matching close in lookahead. This lets the outer scanner
    // resume without consuming the separator or any following comments.
    fn members(&mut self, form: Form, depth: usize) -> bool {
        if depth >= 24 {
            return false;
        }
        self.lines();
        while !self.at(b'}') {
            if matches!(form, Form::Literal) {
                if !self.expression(depth + 1) {
                    return false;
                }
                if self.eat(b':') {
                    self.lines();
                    if !self.expression(depth + 1) {
                        return false;
                    }
                }
                if self.at(b'}') {
                    break;
                }
                if matches!(self.head, Token::Newline) {
                    self.missing_comma = true;
                    return false;
                }
                if !self.eat(b',') {
                    return false;
                }
            } else {
                let valid = match form {
                    Form::Struct => self.field(depth + 1),
                    Form::Interface => self.interface_element(depth + 1),
                    Form::Literal => unreachable!(),
                };
                if !valid {
                    return false;
                }
                if self.at(b'}') {
                    break;
                }
                if !self.eat(b';') && !matches!(self.head, Token::Newline) {
                    return false;
                }
            }
            self.lines();
        }
        true
    }

    fn nested(&mut self, form: Form, depth: usize) -> bool {
        self.eat(b'{') && self.members(form, depth) && self.eat(b'}')
    }

    fn field(&mut self, depth: usize) -> bool {
        if self.eat(b'*') {
            if !self.name() || !self.named_tail(depth) {
                return false;
            }
        } else if !self.name() {
            return false;
        } else if self.at(b',') {
            while self.eat(b',') {
                if !self.name() {
                    return false;
                }
            }
            if !self.ty(depth) {
                return false;
            }
        } else if self.after_name(depth).is_none() {
            return false;
        }
        if let Token::Literal(tag) = self.head {
            if !simple_literal(tag, true) {
                return false;
            }
            self.bump();
        }
        true
    }

    // After an identifier, distinguish an embedded type (false) from a
    // name followed by its type (true). Ambiguous array lengths fall back.
    fn after_name(&mut self, depth: usize) -> Option<bool> {
        if self.at(b'.') {
            return self.named_tail(depth).then_some(false);
        }
        if self.eat(b'[') {
            if self.at(b']') || matches!(self.head,Token::Word(s) if decimal(s)) {
                return self.array_tail(depth).then_some(true);
            }
            return self.arguments(depth).then_some(false);
        }
        if matches!(
            self.head,
            Token::Literal(_) | Token::Newline | Token::Punct(b',' | b';' | b')' | b'}', _)
        ) {
            return Some(false);
        }
        self.ty(depth).then_some(true)
    }

    fn interface_element(&mut self, depth: usize) -> bool {
        if self.name() {
            if self.at(b'(') {
                return self.signature(depth);
            }
            if !self.named_tail(depth) {
                return false;
            }
        } else {
            self.eat(b'~');
            if !self.ty(depth) {
                return false;
            }
        }
        while self.eat(b'|') {
            self.lines();
            self.eat(b'~');
            if !self.ty(depth) {
                return false;
            }
        }
        true
    }

    fn signature(&mut self, depth: usize) -> bool {
        if !self.parameters(depth) {
            return false;
        }
        if self.at(b'(') {
            return self.parameters(depth);
        }
        matches!(
            self.head,
            Token::Newline
                | Token::Literal(_)
                | Token::Punct(b';' | b',' | b')' | b'}' | b']' | b'|' | b'{', _)
        ) || self.ty(depth)
    }

    fn parameters(&mut self, depth: usize) -> bool {
        if !self.eat(b'(') {
            return false;
        }
        self.lines();
        let mut named = None;
        while !self.at(b')') {
            let style = if self.name() {
                let Some(style) = self.after_name(depth) else {
                    return false;
                };
                style
            } else {
                if !self.ty(depth) {
                    return false;
                }
                false
            };
            if named.replace(style).is_some_and(|was| was != style) {
                return false;
            }
            if !self.eat(b',') {
                break;
            }
            self.lines();
        }
        self.eat(b')')
    }

    fn array_tail(&mut self, depth: usize) -> bool {
        if matches!(self.head, Token::Word(s) if decimal(s)) {
            self.bump();
        }
        self.eat(b']') && self.ty(depth + 1)
    }

    fn arguments(&mut self, depth: usize) -> bool {
        if !self.ty(depth + 1) {
            return false;
        }
        while self.eat(b',') {
            self.lines();
            if self.at(b']') {
                break;
            }
            if !self.ty(depth + 1) {
                return false;
            }
        }
        self.eat(b']')
    }

    fn named_tail(&mut self, depth: usize) -> bool {
        if self.eat(b'.') && !self.name() {
            return false;
        }
        !self.eat(b'[') || self.arguments(depth)
    }

    fn arrow(&mut self) -> bool {
        let Token::Punct(b'<', at) = self.head else {
            return false;
        };
        self.bump();
        matches!(self.head, Token::Punct(b'-', next) if next == at + 1) && self.eat(b'-')
    }

    fn ty(&mut self, depth: usize) -> bool {
        if depth >= 24 {
            return false;
        }
        match self.head {
            Token::Word("map") => {
                self.bump();
                self.eat(b'[') && self.ty(depth + 1) && self.eat(b']') && self.ty(depth + 1)
            }
            Token::Word("struct" | "interface") => {
                let form = if matches!(self.head, Token::Word("struct")) {
                    Form::Struct
                } else {
                    Form::Interface
                };
                self.bump();
                self.nested(form, depth + 1)
            }
            Token::Word("chan") => {
                self.bump();
                if self.at(b'<') && !self.arrow() {
                    return false;
                }
                self.ty(depth + 1)
            }
            Token::Punct(b'<', _) => {
                if !self.arrow() || !matches!(self.head, Token::Word("chan")) {
                    return false;
                }
                self.bump();
                self.ty(depth + 1)
            }
            Token::Word("func") => {
                self.bump();
                self.signature(depth + 1)
            }
            Token::Punct(b'*', _) => {
                self.bump();
                self.ty(depth + 1)
            }
            Token::Punct(b'[', _) => {
                self.bump();
                self.array_tail(depth)
            }
            _ => self.name() && self.named_tail(depth),
        }
    }

    fn expression(&mut self, depth: usize) -> bool {
        if depth >= 24 {
            return false;
        }
        if self.at(b'{') {
            return self.nested(Form::Literal, depth);
        }
        let address = self.eat(b'&');
        if !address && matches!(self.head, Token::Punct(b'+' | b'-' | b'^' | b'!' | b'*', _)) {
            self.bump();
        }
        match self.head {
            Token::Word(s) if decimal(s) && !address => {
                self.bump();
                true
            }
            Token::Literal(s) if !address && simple_literal(s, false) => {
                self.bump();
                true
            }
            Token::Punct(b'[', _) | Token::Word("map" | "struct") => {
                self.ty(depth) && self.nested(Form::Literal, depth)
            }
            _ => {
                if !self.name() {
                    return false;
                }
                let mut selectors = 0;
                while self.eat(b'.') {
                    if !self.name() {
                        return false;
                    }
                    selectors += 1;
                }
                if self.eat(b'[') {
                    return selectors <= 1
                        && self.arguments(depth)
                        && self.nested(Form::Literal, depth);
                }
                !self.at(b'{') || (selectors <= 1 && self.nested(Form::Literal, depth))
            }
        }
    }
}
