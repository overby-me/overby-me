use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Literals
    Number(f64),
    StringLit(String),
    Regex(String),

    // Identifiers and keywords
    Ident(String),
    Begin,
    End,
    If,
    Else,
    While,
    For,
    Do,
    In,
    Delete,
    Print,
    Printf,
    Getline,
    Next,
    NextFile,
    Exit,
    Function,
    Return,
    Break,
    Continue,
    Switch,
    Case,
    Default,

    // Operators
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    PercentAssign,
    CaretAssign,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
    Not,
    Match,
    NotMatch,
    Increment,
    Decrement,
    Append,

    // Delimiters
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Semicolon,
    Comma,
    Dollar,
    Pipe,
    PipeBoth,
    Question,
    Colon,

    // Special
    Newline,
    Eof,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Token::Number(n) => write!(f, "{n}"),
            Token::StringLit(s) => write!(f, "\"{s}\""),
            Token::Ident(s) => write!(f, "{s}"),
            _ => write!(f, "{self:?}"),
        }
    }
}

pub struct Lexer {
    input: Vec<char>,
    pos: usize,
    tokens: Vec<Token>,
    pub token_lines: Vec<usize>,
    pub token_cols: Vec<usize>,
    line: usize,
    col: usize,
    warned_escapes: std::collections::HashSet<char>,
}

impl Lexer {
    pub fn new(input: &str) -> Self {
        Lexer {
            input: input.chars().collect(),
            pos: 0,
            tokens: Vec::new(),
            token_lines: Vec::new(),
            token_cols: Vec::new(),
            line: 1,
            col: 1,
            warned_escapes: std::collections::HashSet::new(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.input.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.input.get(self.pos).copied();
        if let Some(c) = ch {
            self.pos += 1;
            if c == '\n' {
                self.col = 1;
            } else {
                self.col += 1;
            }
        }
        ch
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.input.get(self.pos + offset).copied()
    }

    fn skip_whitespace(&mut self) {
        while let Some(ch) = self.peek() {
            if ch == ' ' || ch == '\t' || ch == '\r' {
                self.advance();
            } else if ch == '\\' && self.peek_at(1) == Some('\n') {
                self.advance();
                self.advance();
            } else if ch == '#' {
                while let Some(c) = self.peek() {
                    if c == '\n' {
                        break;
                    }
                    self.advance();
                }
            } else {
                break;
            }
        }
    }

    fn read_string(&mut self) -> String {
        let mut s = String::new();
        let mut terminated = false;
        // skip opening quote
        self.advance();
        while let Some(ch) = self.advance() {
            if ch == '\\' {
                if let Some(esc) = self.advance() {
                    match esc {
                        'n' => s.push('\n'),
                        't' => s.push('\t'),
                        'r' => s.push('\r'),
                        '\\' => s.push('\\'),
                        '"' => s.push('"'),
                        'a' => s.push('\x07'),
                        'b' => s.push('\x08'),
                        'f' => s.push('\x0C'),
                        'v' => s.push('\x0B'),
                        '/' => s.push('/'),
                        // The string goes on in the next line.
                        '\n' => {}
                        // A character by its number, with up to eight digits.
                        'u' if self.peek().is_some_and(|c| c.is_ascii_hexdigit()) => {
                            let mut number = 0u32;
                            for _ in 0..8 {
                                let Some(digit) = self.peek().and_then(|c| c.to_digit(16)) else {
                                    break;
                                };
                                number = number.wrapping_mul(16).wrapping_add(digit);
                                self.advance();
                            }
                            s.push(char::from_u32(number).unwrap_or('?'));
                        }
                        // Hex escape: \xNN
                        'x' => {
                            let mut hex = 0u32;
                            let mut count = 0;
                            while count < 2 {
                                if let Some(c) = self.peek() {
                                    if c.is_ascii_hexdigit() {
                                        hex = hex * 16 + c.to_digit(16).unwrap();
                                        self.advance();
                                        count += 1;
                                    } else {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                            }
                            if count > 0 {
                                if let Some(ch) = Some(crate::text::raw_char(hex as u8)) {
                                    s.push(ch);
                                }
                            } else {
                                s.push('\\');
                                s.push('x');
                            }
                        }
                        // Octal escapes: \0, \NNN
                        '0'..='7' => {
                            let mut oct = (esc as u32) - ('0' as u32);
                            // Read up to 2 more octal digits
                            for _ in 0..2 {
                                if let Some(c) = self.peek() {
                                    if ('0'..='7').contains(&c) {
                                        oct = oct * 8 + (c as u32 - '0' as u32);
                                        self.advance();
                                    } else {
                                        break;
                                    }
                                }
                            }
                            if let Some(ch) = Some(crate::text::raw_char(oct as u8)) {
                                s.push(ch);
                            }
                        }
                        _ => {
                            // Only warn for escapes that are truly unknown
                            // Skip digits, regex metachar escapes, and common chars
                            if !"0123456789[](){}|.^$*+?&-<>=#;:!~%".contains(esc)
                                && self.warned_escapes.insert(esc)
                            {
                                if esc == 'u' || esc == 'U' {
                                    eprintln!(
                                        "awk: warning: no hex digits in `\\{esc}' escape sequence"
                                    );
                                } else {
                                    eprintln!(
                                        "awk: warning: regexp escape sequence `\\{esc}' is not a known regexp operator"
                                    );
                                }
                            }
                            s.push('\\');
                            s.push(esc);
                        }
                    }
                }
            } else if ch == '"' {
                terminated = true;
                break;
            } else if ch == '\n' {
                // Newline inside string = unterminated
                break;
            } else {
                s.push(ch);
            }
        }
        if !terminated {
            // Get the source line for context
            let src_line = self.input[..self.pos]
                .iter()
                .collect::<String>()
                .lines()
                .last()
                .unwrap_or("")
                .to_string();
            let full_line = if !src_line.is_empty() {
                // Find the full line
                let line_start = self.input[..self.pos]
                    .iter()
                    .rposition(|&c| c == '\n')
                    .map(|p| p + 1)
                    .unwrap_or(0);
                self.input[line_start..]
                    .iter()
                    .take_while(|&&c| c != '\n')
                    .collect::<String>()
            } else {
                String::new()
            };
            eprintln!("awk: {full_line}");
            eprintln!("awk:         ^ unterminated string");
            std::process::exit(2);
        }
        s
    }

    fn read_regex(&mut self) -> String {
        // skip opening /
        self.advance();
        self.read_regex_body()
    }

    /// Look-ahead heuristic for the ambiguous `/=` case: at the current
    /// position we've just consumed a `/` and the next char is `=`. Return
    /// true if we think this is actually a regex literal like `/=…/` rather
    /// than a compound-assignment operator. Heuristic: the previous token
    /// must be one that can plausibly be concatenated with a regex (an
    /// identifier/number/etc.), *and* a closing `/` must appear before any
    /// statement terminator (`;`, `}`, newline, EOF). Otherwise treat as
    /// `/=`. This mirrors gawk's want_regexp disambiguation just narrowly
    /// enough to handle patterns like `print c /= d/`.
    fn slash_eq_looks_like_regex(&self) -> bool {
        // Only kick in for tokens where concatenation with a regex is the
        // plausible reading — otherwise normal `/=` compound assignment wins.
        fn is_value_token(t: &Token) -> bool {
            matches!(
                t,
                Token::Ident(_)
                    | Token::RParen
                    | Token::RBracket
                    | Token::Number(_)
                    | Token::StringLit(_)
                    | Token::Regex(_)
            )
        }
        // Need the previous token to be a value…
        let n = self.tokens.len();
        if n == 0 || !is_value_token(&self.tokens[n - 1]) {
            return false;
        }
        // …and the token before that to also be a value, so we're clearly
        // inside a concatenation chain (e.g. `print $re c /= d/`) rather
        // than the start of a compound assignment (e.g. `print c /= d`).
        if n < 2 || !is_value_token(&self.tokens[n - 2]) {
            return false;
        }
        // Scan forward for a closing `/` before any statement terminator.
        // Respect bracket classes (a `/` inside `[...]` is literal).
        let mut i = self.pos; // currently pointing at `=`
        if self.input.get(i) != Some(&'=') {
            return false;
        }
        i += 1;
        let mut in_class = false;
        let mut class_chars = 0usize;
        while i < self.input.len() {
            let ch = self.input[i];
            match ch {
                '\\' => {
                    i += 2;
                    if in_class {
                        class_chars += 1;
                    }
                    continue;
                }
                '[' if !in_class => {
                    in_class = true;
                    class_chars = 0;
                    if self.input.get(i + 1) == Some(&'^') {
                        i += 1;
                    }
                }
                ']' if in_class && class_chars > 0 => {
                    in_class = false;
                }
                '/' if !in_class => return true,
                '\n' | ';' | '}' if !in_class => return false,
                _ => {
                    if in_class {
                        class_chars += 1;
                    }
                }
            }
            i += 1;
        }
        false
    }

    /// Read the body of a regex literal up to (and including) the closing
    /// `/`, starting from the current position (i.e. the opening `/` must
    /// have been consumed already). Handles bracket classes so `/` inside
    /// `[...]` is literal, and `]` as the first char of a class is literal.
    fn read_regex_body(&mut self) -> String {
        let mut s = String::new();
        let mut in_class = false;
        let mut class_chars = 0usize;
        while let Some(ch) = self.advance() {
            if ch == '\\' {
                if let Some(next) = self.advance() {
                    if next == '/' && !in_class {
                        s.push('/');
                    } else {
                        // Warn about unknown regex escapes at parse time (like gawk)
                        if !"dDwWsSbBtbnrfaxy<>`'0123456789.^$*+?()[]{}|\\/&-".contains(next)
                            && self.warned_escapes.insert(next)
                        {
                            if next == 'u' {
                                eprintln!("awk: warning: no hex digits in `\\u' escape sequence");
                            } else {
                                eprintln!(
                                    "awk: warning: regexp escape sequence `\\{next}' is not a known regexp operator"
                                );
                            }
                        }
                        s.push('\\');
                        s.push(next);
                        if in_class {
                            class_chars += 1;
                        }
                    }
                }
            } else if ch == '[' && !in_class {
                in_class = true;
                class_chars = 0;
                s.push(ch);
                // Allow leading `^` without counting toward class_chars, so a
                // following `]` stays literal.
                if let Some('^') = self.peek() {
                    s.push('^');
                    self.advance();
                }
            } else if ch == ']' && in_class && class_chars > 0 {
                in_class = false;
                s.push(ch);
            } else if ch == '/' && !in_class {
                break;
            } else {
                s.push(ch);
                if in_class {
                    class_chars += 1;
                }
            }
        }
        s
    }

    fn read_number(&mut self) -> f64 {
        let mut s = String::new();
        if self.peek() == Some('0')
            && (self.peek_at(1) == Some('x') || self.peek_at(1) == Some('X'))
            && self.peek_at(2).is_some_and(|c| c.is_ascii_hexdigit())
        {
            s.push(self.advance().unwrap()); // 0
            s.push(self.advance().unwrap()); // x
            while let Some(ch) = self.peek() {
                if ch.is_ascii_hexdigit() {
                    s.push(self.advance().unwrap());
                } else {
                    break;
                }
            }
            return i64::from_str_radix(&s[2..], 16).unwrap_or(0) as f64;
        }
        let mut has_dot = false;
        let mut has_exp = false;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_digit() {
                s.push(self.advance().unwrap());
            } else if ch == '.' && !has_dot && !has_exp {
                has_dot = true;
                s.push(self.advance().unwrap());
            } else if (ch == 'e' || ch == 'E')
                && !has_exp
                && !s.is_empty()
                && s.chars().last().is_some_and(|c| c.is_ascii_digit())
            {
                // Only consume 'e'/'E' if followed by digits or sign+digits
                let next = self.peek_at(1);
                let has_exp_digits = if next == Some('+') || next == Some('-') {
                    self.peek_at(2).is_some_and(|c| c.is_ascii_digit())
                } else {
                    next.is_some_and(|c| c.is_ascii_digit())
                };
                if has_exp_digits {
                    has_exp = true;
                    s.push(self.advance().unwrap()); // e/E
                    if self.peek() == Some('+') || self.peek() == Some('-') {
                        s.push(self.advance().unwrap());
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let is_octal = s.len() > 1 && s.starts_with('0') && s.chars().all(|c| c.is_digit(8));
        if is_octal {
            let digit = |value, c: char| value * 8.0 + f64::from(c.to_digit(8).unwrap_or(0));
            return s.chars().fold(0.0, digit);
        }
        s.parse().unwrap_or(0.0)
    }

    fn read_ident(&mut self) -> String {
        let mut s = String::new();
        while let Some(ch) = self.peek() {
            if ch.is_alphanumeric() || ch == '_' {
                s.push(self.advance().unwrap());
            } else {
                break;
            }
        }
        s
    }

    fn can_be_regex(&self) -> bool {
        // A '/' is a regex if the previous token is one that can precede a regex
        if let Some(last) = self.tokens.last() {
            matches!(
                last,
                Token::Newline
                    | Token::Semicolon
                    | Token::LBrace
                    | Token::RBrace
                    | Token::LParen
                    | Token::Comma
                    | Token::Not
                    | Token::And
                    | Token::Or
                    | Token::Match
                    | Token::NotMatch
                    | Token::Print
                    | Token::Printf
                    | Token::Return
                    | Token::Pipe
                    | Token::Assign
                    | Token::PlusAssign
                    | Token::MinusAssign
                    | Token::StarAssign
                    | Token::SlashAssign
                    | Token::PercentAssign
                    | Token::CaretAssign
                    | Token::Colon
                    | Token::Question
                    | Token::Dollar
                    | Token::Plus
                    | Token::Minus
                    | Token::Star
                    | Token::Percent
                    | Token::Case
            )
        } else {
            true // beginning of input
        }
    }

    pub fn tokenize(&mut self) -> Vec<Token> {
        loop {
            self.skip_whitespace();
            let ch = match self.peek() {
                Some(c) => c,
                None => {
                    self.token_lines.push(self.line);
                    self.token_cols.push(self.col);
                    self.tokens.push(Token::Eof);
                    break;
                }
            };

            let tok_col = self.col;
            let tok = match ch {
                '\n' => {
                    self.advance();
                    Token::Newline
                }
                '"' => Token::StringLit(self.read_string()),
                '/' if self.can_be_regex() => Token::Regex(self.read_regex()),
                '0'..='9' | '.'
                    if ch.is_ascii_digit() || {
                        ch == '.' && self.peek_at(1).is_some_and(|c| c.is_ascii_digit())
                    } =>
                {
                    Token::Number(self.read_number())
                }
                'a'..='z' | 'A'..='Z' | '_' => {
                    let ident = self.read_ident();
                    match ident.as_str() {
                        "BEGIN" => Token::Begin,
                        "END" => Token::End,
                        "if" => Token::If,
                        "else" => Token::Else,
                        "while" => Token::While,
                        "for" => Token::For,
                        "do" => Token::Do,
                        "in" => Token::In,
                        "delete" => Token::Delete,
                        "print" => Token::Print,
                        "printf" => Token::Printf,
                        "getline" => Token::Getline,
                        "next" => Token::Next,
                        "nextfile" => Token::NextFile,
                        "switch" => Token::Switch,
                        "case" => Token::Case,
                        "default" => Token::Default,
                        "exit" => Token::Exit,
                        "function" => Token::Function,
                        "return" => Token::Return,
                        "break" => Token::Break,
                        "continue" => Token::Continue,
                        _ => Token::Ident(ident),
                    }
                }
                '+' => {
                    self.advance();
                    if self.peek() == Some('+') {
                        self.advance();
                        Token::Increment
                    } else if self.peek() == Some('=') {
                        self.advance();
                        Token::PlusAssign
                    } else {
                        Token::Plus
                    }
                }
                '-' => {
                    self.advance();
                    if self.peek() == Some('-') {
                        self.advance();
                        Token::Decrement
                    } else if self.peek() == Some('=') {
                        self.advance();
                        Token::MinusAssign
                    } else {
                        Token::Minus
                    }
                }
                '*' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        Token::StarAssign
                    } else if self.peek() == Some('*') {
                        self.advance();
                        if self.peek() == Some('=') {
                            self.advance();
                            Token::CaretAssign
                        } else {
                            Token::Caret
                        }
                    } else {
                        Token::Star
                    }
                }
                '/' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        // `/=` after an expression-like token is ambiguous:
                        // it could be a compound `/= b` assignment, or the
                        // start of a regex literal like `/= b/` whose first
                        // content character happens to be `=`. gawk
                        // disambiguates via parser look-ahead (want_regexp).
                        // We approximate: if the previous token was an
                        // identifier/close-paren/… and there's a matching `/`
                        // before any statement terminator, treat this as a
                        // regex whose content starts with `=`. Otherwise
                        // emit SlashAssign.
                        if self.slash_eq_looks_like_regex() {
                            self.advance(); // consume '='
                            let mut content = String::from("=");
                            content.push_str(&self.read_regex_body());
                            Token::Regex(content)
                        } else {
                            self.advance();
                            Token::SlashAssign
                        }
                    } else {
                        Token::Slash
                    }
                }
                '%' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        Token::PercentAssign
                    } else {
                        Token::Percent
                    }
                }
                '^' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        Token::CaretAssign
                    } else {
                        Token::Caret
                    }
                }
                '=' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        Token::Eq
                    } else {
                        Token::Assign
                    }
                }
                '!' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        Token::Ne
                    } else if self.peek() == Some('~') {
                        self.advance();
                        Token::NotMatch
                    } else {
                        Token::Not
                    }
                }
                '<' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        Token::Le
                    } else {
                        Token::Lt
                    }
                }
                '>' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        Token::Ge
                    } else if self.peek() == Some('>') {
                        self.advance();
                        Token::Append
                    } else {
                        Token::Gt
                    }
                }
                '&' => {
                    self.advance();
                    if self.peek() == Some('&') {
                        self.advance();
                        Token::And
                    } else {
                        // lone & not typically used in awk but handle gracefully
                        Token::Ident("&".to_string())
                    }
                }
                '|' => {
                    self.advance();
                    if self.peek() == Some('|') {
                        self.advance();
                        Token::Or
                    } else if self.peek() == Some('&') {
                        self.advance();
                        Token::PipeBoth
                    } else {
                        Token::Pipe
                    }
                }
                '~' => {
                    self.advance();
                    Token::Match
                }
                '(' => {
                    self.advance();
                    Token::LParen
                }
                ')' => {
                    self.advance();
                    Token::RParen
                }
                '{' => {
                    self.advance();
                    Token::LBrace
                }
                '}' => {
                    self.advance();
                    Token::RBrace
                }
                '[' => {
                    self.advance();
                    Token::LBracket
                }
                ']' => {
                    self.advance();
                    Token::RBracket
                }
                ';' => {
                    self.advance();
                    Token::Semicolon
                }
                ',' => {
                    self.advance();
                    Token::Comma
                }
                '$' => {
                    self.advance();
                    Token::Dollar
                }
                '?' => {
                    self.advance();
                    Token::Question
                }
                ':' => {
                    self.advance();
                    Token::Colon
                }
                _ => {
                    self.advance();
                    continue;
                }
            };

            if matches!(tok, Token::Newline) {
                self.line += 1;
            }
            self.token_lines.push(self.line);
            self.token_cols.push(tok_col);
            self.tokens.push(tok);
        }

        self.tokens.clone()
    }
}
