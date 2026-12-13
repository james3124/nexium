//! CSS stylesheet parser producing rules, declarations and component values.

use crate::engine::dom::selectors::parse_selector_list_with_namespaces;
use crate::engine::dom::{ComplexSelector, NamespaceSelector};

use super::tokenizer::{Token, Tokenizer};
use super::values::{Length, Viewport, ident, number, parse_length, significant};

#[derive(Clone, Debug, Default)]
pub struct Stylesheet {
    pub rules: Vec<Rule>,
    /// `@namespace` declarations in source order.
    pub namespaces: Vec<NamespaceDeclaration>,
}

/// A parsed `@namespace` declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceDeclaration {
    /// Namespace prefix, or `None` for the default namespace.
    pub prefix: Option<String>,
    pub url: String,
}

#[derive(Clone, Debug)]
pub enum Rule {
    Style(StyleRule),
    Media(MediaRule),
    Import(ImportRule),
    Supports(SupportsRule),
    FontFace(FontFaceRule),
}

/// A parsed `@font-face` rule. `weight` is the first (lowest) value of the
/// `font-weight` descriptor range (`weight_max` holds the second value, if
/// any); `style` is the lowercased `font-style` descriptor (`"normal"`,
/// `"italic"` or `"oblique"`); `stretch` records `font-stretch` verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFaceRule {
    pub family: String,
    pub srcs: Vec<FontFaceSource>,
    pub weight: u16,
    pub weight_max: Option<u16>,
    pub style: String,
    pub stretch: Option<String>,
}

impl FontFaceRule {
    /// True when the `font-style` descriptor asks for an italic/oblique face.
    pub fn is_italic(&self) -> bool {
        self.style.starts_with("italic") || self.style.starts_with("oblique")
    }
}

/// One entry of an `@font-face` `src` descriptor, in source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontFaceSource {
    Url {
        url: String,
        /// The `format(...)` hint that followed the `url(...)`, if any.
        format: Option<String>,
    },
    /// A `local(...)` source: a font installed on the user's system. The
    /// renderer has no local-font store, so these are recorded but not used.
    Local(String),
}

#[derive(Clone, Debug)]
pub struct ImportRule {
    pub url: String,
    pub media: Vec<MediaQuery>,
}

#[derive(Clone, Debug)]
pub struct SupportsRule {
    pub condition: SupportsCondition,
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug)]
pub enum SupportsCondition {
    Declaration {
        name: String,
        value: Vec<ComponentValue>,
    },
    And(Vec<SupportsCondition>),
    Or(Vec<SupportsCondition>),
    Not(Box<SupportsCondition>),
    Never,
}

#[derive(Clone, Debug)]
pub struct StyleRule {
    pub selectors: Vec<ComplexSelector>,
    pub declarations: Vec<Declaration>,
}

#[derive(Clone, Debug)]
pub struct MediaRule {
    pub queries: Vec<MediaQuery>,
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, Default)]
pub struct MediaQuery {
    pub negated: bool,
    pub media_type: Option<String>,
    pub conditions: Vec<MediaCondition>,
    pub unsupported: bool,
}

#[derive(Clone, Debug)]
pub struct MediaCondition {
    pub feature: MediaFeature,
    pub kind: MediaKind,
    pub value: f32,
    /// Unresolved length for `width`/`height` features, so `calc()`, `min()`,
    /// `max()` and `clamp()` can be resolved against the viewport at match
    /// time. `None` for keyword/ratio features.
    pub length: Option<Length>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaFeature {
    Width,
    Height,
    Orientation,
    AspectRatio,
    ColorScheme,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Min,
    Max,
    Exact,
}

impl MediaQuery {
    pub fn matches(&self, width: f32, height: f32) -> bool {
        if self.unsupported {
            return false;
        }
        if let Some(media_type) = &self.media_type
            && !matches!(media_type.as_str(), "all" | "screen")
        {
            return false;
        }
        let satisfies = self.conditions.iter().all(|condition| {
            let actual = match condition.feature {
                MediaFeature::Width => width,
                MediaFeature::Height => height,
                MediaFeature::Orientation => {
                    if width > height {
                        2.0
                    } else {
                        1.0
                    }
                }
                MediaFeature::AspectRatio => {
                    if height > 0.0 {
                        width / height
                    } else {
                        1.0
                    }
                }
                MediaFeature::ColorScheme => 1.0,
            };
            // Media-query relative units resolve against the initial font
            // size, not the document's root font size.
            let expected = match condition.length {
                Some(length) => length
                    .resolve(16.0, 16.0, Viewport { width, height }, width)
                    .unwrap_or(f32::NAN),
                None => condition.value,
            };
            match condition.kind {
                MediaKind::Min => actual >= expected,
                MediaKind::Max => actual <= expected,
                MediaKind::Exact => {
                    if matches!(condition.feature, MediaFeature::AspectRatio) {
                        (actual - expected).abs() < 0.01
                    } else {
                        (actual - expected).abs() < 0.5
                    }
                }
            }
        });
        if self.negated { !satisfies } else { satisfies }
    }
}

impl MediaRule {
    pub fn matches(&self, width: f32, height: f32) -> bool {
        self.queries
            .iter()
            .any(|query| query.matches(width, height))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    pub name: String,
    pub value: Vec<ComponentValue>,
    pub important: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ComponentValue {
    Ident(String),
    Function {
        name: String,
        args: Vec<ComponentValue>,
    },
    Hash {
        value: String,
        id: bool,
    },
    StringLiteral(String),
    Url(String),
    Delim(char),
    Number(f64),
    Percentage(f64),
    Dimension {
        value: f64,
        unit: String,
    },
    Whitespace,
    Colon,
    Comma,
    LParen,
    RParen,
    LBracket,
    RBracket,
}

pub fn parse_stylesheet(input: &str) -> Stylesheet {
    let tokens = tokenize(input);
    let mut parser = Parser::new(tokens);
    let rules = parser.parse_rule_list(false);
    Stylesheet {
        rules,
        namespaces: parser.namespaces,
    }
}

/// Parse a declaration list (e.g. the contents of a `style` attribute).
pub fn parse_declaration_list(input: &str) -> Vec<Declaration> {
    let tokens = tokenize(input);
    let mut parser = Parser::new(tokens);
    parser.parse_declarations()
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut tokenizer = Tokenizer::new(input);
    let mut tokens = Vec::new();
    while let Some(token) = tokenizer.next_token() {
        tokens.push(token);
    }
    tokens
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    namespaces: Vec<NamespaceDeclaration>,
    /// Lowercased prefix -> namespace, for selector parsing.
    prefixes: Vec<(String, NamespaceSelector)>,
    default_namespace: Option<NamespaceSelector>,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            pos: 0,
            namespaces: Vec::new(),
            prefixes: Vec::new(),
            default_namespace: None,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        token
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(Token::Whitespace)) {
            self.pos += 1;
        }
    }

    fn parse_rule_list(&mut self, inside_block: bool) -> Vec<Rule> {
        let mut rules = Vec::new();
        loop {
            self.skip_whitespace();
            while matches!(self.peek(), Some(Token::Semicolon)) {
                self.pos += 1;
                self.skip_whitespace();
            }
            let Some(token) = self.peek() else {
                break;
            };
            if inside_block && matches!(token, Token::RBrace) {
                break;
            }
            match token.clone() {
                Token::AtKeyword(name) => {
                    self.pos += 1;
                    if let Some(rule) = self.parse_at_rule(&name) {
                        rules.push(rule);
                    }
                }
                Token::RBrace => {
                    // Stray closing brace at top level: skip it.
                    self.pos += 1;
                }
                _ => {
                    if let Some(rule) = self.parse_style_rule() {
                        rules.push(rule);
                    }
                }
            }
        }
        rules
    }

    fn parse_at_rule(&mut self, name: &str) -> Option<Rule> {
        let prelude_start = self.pos;
        let mut depth = 0usize;
        let mut end = None;
        for index in self.pos..self.tokens.len() {
            match &self.tokens[index] {
                Token::Function(_) | Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                Token::Semicolon if depth == 0 => {
                    end = Some(index);
                    break;
                }
                Token::LBrace if depth == 0 => {
                    end = Some(index);
                    break;
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            self.pos = self.tokens.len();
            return None;
        };

        let prelude = self.tokens[prelude_start..end].to_vec();
        self.pos = end;

        if name.eq_ignore_ascii_case("namespace") {
            if let Some(declaration) = parse_namespace_declaration(&prelude) {
                let selector = namespace_selector_for_url(&declaration.url);
                if let Some(prefix) = &declaration.prefix {
                    let key = prefix.to_ascii_lowercase();
                    if let Some(existing) = self.prefixes.iter_mut().find(|(name, _)| *name == key)
                    {
                        existing.1 = selector;
                    } else {
                        self.prefixes.push((key, selector));
                    }
                } else {
                    self.default_namespace = Some(selector);
                }
                self.namespaces.push(declaration);
            }
            match self.peek() {
                Some(Token::Semicolon) => self.pos += 1,
                Some(Token::LBrace) => {
                    self.pos += 1;
                    self.skip_block();
                }
                _ => {}
            }
            return None;
        }

        if name.eq_ignore_ascii_case("import") {
            let mut url = None;
            let mut media_start = prelude.len();
            for (index, token) in prelude.iter().enumerate() {
                if let Token::Url(value) = token {
                    url = Some(value.clone());
                    media_start = index + 1;
                    break;
                }
            }
            if url.is_none() {
                for (index, token) in prelude.iter().enumerate() {
                    if let Token::StringLiteral(value) = token {
                        url = Some(value.clone());
                        media_start = index + 1;
                        while matches!(prelude.get(media_start), Some(Token::RParen)) {
                            media_start += 1;
                        }
                        break;
                    }
                }
            }
            if matches!(self.peek(), Some(Token::Semicolon)) {
                self.pos += 1;
            }
            return url.map(|url| {
                Rule::Import(ImportRule {
                    url,
                    media: parse_media_prelude(&prelude[media_start..]),
                })
            });
        }

        if name.eq_ignore_ascii_case("supports") {
            if !matches!(self.peek(), Some(Token::LBrace)) {
                if matches!(self.peek(), Some(Token::Semicolon)) {
                    self.pos += 1;
                }
                return None;
            }
            self.pos += 1;
            let rules = self.parse_rule_list(true);
            self.expect_rbrace();
            return Some(Rule::Supports(SupportsRule {
                condition: parse_supports_prelude(&prelude),
                rules,
            }));
        }

        if name.eq_ignore_ascii_case("media") {
            let opening = matches!(self.peek(), Some(Token::LBrace));
            if !opening {
                self.pos += 1; // semicolon
                return None;
            }
            self.pos += 1;
            let rules = self.parse_rule_list(true);
            self.expect_rbrace();
            let queries = parse_media_prelude(&prelude);
            if queries.is_empty() {
                return None;
            }
            return Some(Rule::Media(MediaRule { queries, rules }));
        }

        if name.eq_ignore_ascii_case("font-face") {
            if !matches!(self.peek(), Some(Token::LBrace)) {
                if matches!(self.peek(), Some(Token::Semicolon)) {
                    self.pos += 1;
                }
                return None;
            }
            self.pos += 1;
            let declarations = self.parse_declarations();
            self.expect_rbrace();
            return build_font_face_rule(&declarations).map(Rule::FontFace);
        }

        // Unsupported at-rules: skip a declaration or a whole block.
        match self.peek() {
            Some(Token::Semicolon) => self.pos += 1,
            Some(Token::LBrace) => {
                self.pos += 1;
                self.skip_block();
            }
            _ => {}
        }
        None
    }

    fn skip_block(&mut self) {
        let mut depth = 1usize;
        while let Some(token) = self.bump() {
            match token {
                Token::LBrace => depth += 1,
                Token::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    fn expect_rbrace(&mut self) {
        if matches!(self.peek(), Some(Token::RBrace)) {
            self.pos += 1;
        }
    }

    fn parse_style_rule(&mut self) -> Option<Rule> {
        let start = self.pos;
        let mut depth = 0usize;
        let mut brace = None;
        for index in self.pos..self.tokens.len() {
            match &self.tokens[index] {
                Token::Function(_) | Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                Token::LBrace if depth == 0 => {
                    brace = Some(index);
                    break;
                }
                Token::RBrace if depth == 0 => break,
                _ => {}
            }
        }
        let Some(brace) = brace else {
            // Malformed rule without a block: skip to a safe point.
            self.pos = start;
            self.bump();
            return None;
        };
        let selector_tokens = self.tokens[start..brace].to_vec();
        self.pos = brace + 1;

        let declarations = self.parse_declarations();
        self.expect_rbrace();

        let selector_text = tokens_to_text(&selector_tokens);
        let selectors = match parse_selector_list_with_namespaces(
            selector_text.trim(),
            &self.prefixes,
            self.default_namespace,
        ) {
            Ok(selectors) => selectors,
            Err(_) => return None,
        };
        if selectors.is_empty() {
            return None;
        }
        Some(Rule::Style(StyleRule {
            selectors,
            declarations,
        }))
    }

    fn parse_declarations(&mut self) -> Vec<Declaration> {
        let mut declarations = Vec::new();
        loop {
            self.skip_whitespace();
            while matches!(self.peek(), Some(Token::Semicolon)) {
                self.pos += 1;
                self.skip_whitespace();
            }
            let Some(token) = self.peek().cloned() else {
                break;
            };
            if matches!(token, Token::RBrace) {
                break;
            }

            // Property name.
            let name = match token {
                Token::Ident(name) => {
                    self.pos += 1;
                    name
                }
                _ => {
                    // Skip junk until the next declaration boundary.
                    self.skip_to_declaration_end();
                    continue;
                }
            };
            self.skip_whitespace();
            if !matches!(self.peek(), Some(Token::Colon)) {
                self.skip_to_declaration_end();
                continue;
            }
            self.pos += 1;

            // Value tokens until `;` or `}` at top level.
            let value_start = self.pos;
            let mut depth = 0usize;
            let mut end = self.tokens.len();
            for index in self.pos..self.tokens.len() {
                match &self.tokens[index] {
                    Token::Function(_) | Token::LParen | Token::LBracket => depth += 1,
                    Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                    Token::Semicolon if depth == 0 => {
                        end = index;
                        break;
                    }
                    Token::RBrace if depth == 0 => {
                        end = index;
                        break;
                    }
                    _ => {}
                }
            }
            let value_tokens = self.tokens[value_start..end].to_vec();
            self.pos = end;
            if matches!(self.peek(), Some(Token::Semicolon)) {
                self.pos += 1;
            }

            let mut values = parse_component_values(&value_tokens);
            let important = take_important(&mut values);
            let name = if name.starts_with("--") {
                name
            } else {
                name.to_ascii_lowercase()
            };
            declarations.push(Declaration {
                name,
                value: values,
                important,
            });
        }
        declarations
    }

    fn skip_to_declaration_end(&mut self) {
        let mut depth = 0usize;
        while let Some(token) = self.peek() {
            match token {
                Token::Function(_) | Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Semicolon | Token::RBrace if depth == 0 => break,
                _ => {}
            }
            self.pos += 1;
        }
        if matches!(self.peek(), Some(Token::Semicolon)) {
            self.pos += 1;
        }
    }
}

fn parse_component_values(tokens: &[Token]) -> Vec<ComponentValue> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].clone() {
            Token::Function(name) => {
                i += 1;
                let (args, next) = parse_function_args(tokens, i);
                i = next;
                out.push(ComponentValue::Function { name, args });
            }
            token => {
                out.push(token_to_component(token));
                i += 1;
            }
        }
    }
    out
}

fn parse_function_args(tokens: &[Token], mut i: usize) -> (Vec<ComponentValue>, usize) {
    let mut out = Vec::new();
    let mut depth = 0usize;
    while i < tokens.len() {
        match tokens[i].clone() {
            Token::RParen if depth == 0 => {
                i += 1;
                break;
            }
            Token::RParen => {
                depth -= 1;
                out.push(ComponentValue::RParen);
                i += 1;
            }
            Token::LParen => {
                depth += 1;
                out.push(ComponentValue::LParen);
                i += 1;
            }
            Token::Function(name) => {
                i += 1;
                let (args, next) = parse_function_args(tokens, i);
                i = next;
                out.push(ComponentValue::Function { name, args });
            }
            token => {
                out.push(token_to_component(token));
                i += 1;
            }
        }
    }
    (out, i)
}

fn token_to_component(token: Token) -> ComponentValue {
    match token {
        Token::Ident(v) => ComponentValue::Ident(v),
        Token::Function(name) => ComponentValue::Function {
            name,
            args: Vec::new(),
        },
        Token::AtKeyword(v) => ComponentValue::Ident(format!("@{v}")),
        Token::Hash { value, id } => ComponentValue::Hash { value, id },
        Token::StringLiteral(v) => ComponentValue::StringLiteral(v),
        Token::Url(v) => ComponentValue::Url(v),
        Token::Delim(c) => ComponentValue::Delim(c),
        Token::Number(n) => ComponentValue::Number(n),
        Token::Percentage(n) => ComponentValue::Percentage(n),
        Token::Dimension { value, unit } => ComponentValue::Dimension { value, unit },
        Token::Whitespace => ComponentValue::Whitespace,
        Token::Colon => ComponentValue::Colon,
        Token::Semicolon => ComponentValue::Delim(';'),
        Token::Comma => ComponentValue::Comma,
        Token::LBrace => ComponentValue::Delim('{'),
        Token::RBrace => ComponentValue::Delim('}'),
        Token::LParen => ComponentValue::LParen,
        Token::RParen => ComponentValue::RParen,
        Token::LBracket => ComponentValue::LBracket,
        Token::RBracket => ComponentValue::RBracket,
        Token::Cdo => ComponentValue::Delim('<'),
        Token::Cdc => ComponentValue::Delim('>'),
    }
}

fn take_important(values: &mut Vec<ComponentValue>) -> bool {
    let significant: Vec<usize> = values
        .iter()
        .enumerate()
        .filter(|(_, value)| !matches!(value, ComponentValue::Whitespace))
        .map(|(index, _)| index)
        .collect();
    if significant.len() >= 2 {
        let bang = significant[significant.len() - 2];
        let keyword = significant[significant.len() - 1];
        let is_bang = matches!(values[bang], ComponentValue::Delim('!'));
        let is_important = matches!(
            &values[keyword],
            ComponentValue::Ident(text) if text.eq_ignore_ascii_case("important")
        );
        if is_bang && is_important {
            values.truncate(bang);
            return true;
        }
    }
    false
}

fn tokens_to_text(tokens: &[Token]) -> String {
    let mut out = String::new();
    for token in tokens {
        match token {
            Token::Ident(value) => out.push_str(value),
            Token::Function(name) => {
                out.push_str(name);
                out.push('(');
            }
            Token::AtKeyword(name) => {
                out.push('@');
                out.push_str(name);
            }
            Token::Hash { value, .. } => {
                out.push('#');
                out.push_str(value);
            }
            Token::StringLiteral(value) => {
                out.push('"');
                out.push_str(&value.replace('"', "\\\""));
                out.push('"');
            }
            Token::Url(value) => {
                out.push_str("url(");
                out.push_str(value);
                out.push(')');
            }
            Token::Delim(c) => out.push(*c),
            Token::Number(n) => out.push_str(&format_number(*n)),
            Token::Percentage(n) => {
                out.push_str(&format_number(*n));
                out.push('%');
            }
            Token::Dimension { value, unit } => {
                out.push_str(&format_number(*value));
                out.push_str(unit);
            }
            Token::Whitespace => out.push(' '),
            Token::Colon => out.push(':'),
            Token::Semicolon => out.push(';'),
            Token::Comma => out.push(','),
            Token::LBrace => out.push('{'),
            Token::RBrace => out.push('}'),
            Token::LParen => out.push('('),
            Token::RParen => out.push(')'),
            Token::LBracket => out.push('['),
            Token::RBracket => out.push(']'),
            Token::Cdo | Token::Cdc => {}
        }
    }
    out
}

pub fn format_number(value: f64) -> String {
    if value.fract().abs() < f32::EPSILON as f64 {
        format!("{}", value as i64)
    } else {
        let text = format!("{value:.4}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn parse_media_prelude(tokens: &[Token]) -> Vec<MediaQuery> {
    let mut queries = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    for index in 0..=tokens.len() {
        let boundary =
            index == tokens.len() || (depth == 0 && matches!(tokens[index], Token::Comma));
        if boundary {
            let part = &tokens[start..index];
            if part.iter().any(|token| !matches!(token, Token::Whitespace)) {
                queries.push(parse_single_media_query(part));
            }
            start = index + 1;
            continue;
        }
        match &tokens[index] {
            Token::Function(_) | Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    queries
}

fn parse_single_media_query(tokens: &[Token]) -> MediaQuery {
    let mut query = MediaQuery::default();
    let mut i = 0usize;
    skip_token_whitespace(tokens, &mut i);

    if let Some(Token::Ident(name)) = tokens.get(i)
        && name.eq_ignore_ascii_case("not")
    {
        query.negated = true;
        i += 1;
        skip_token_whitespace(tokens, &mut i);
    }
    if let Some(Token::Ident(name)) = tokens.get(i)
        && name.eq_ignore_ascii_case("only")
    {
        i += 1;
        skip_token_whitespace(tokens, &mut i);
    }
    if let Some(Token::Ident(name)) = tokens.get(i)
        && !name.eq_ignore_ascii_case("and")
    {
        let media_type = name.to_ascii_lowercase();
        if !matches!(media_type.as_str(), "all" | "screen" | "print") {
            query.unsupported = true;
        }
        query.media_type = Some(media_type);
        i += 1;
    }

    while i < tokens.len() {
        match &tokens[i] {
            Token::Whitespace | Token::Semicolon | Token::Comma => i += 1,
            Token::LParen => {
                let (inner, next) = take_parenthesized(tokens, i + 1);
                match parse_media_condition_tokens(&inner) {
                    Some(condition) => query.conditions.push(condition),
                    None => query.unsupported = true,
                }
                i = next;
            }
            Token::Function(_) => {
                // A bare function cannot be a media condition; skip it.
                let (_, next) = take_parenthesized(tokens, i + 1);
                query.unsupported = true;
                i = next;
            }
            Token::Ident(name) if name.eq_ignore_ascii_case("and") => i += 1,
            _ => {
                query.unsupported = true;
                i += 1;
            }
        }
    }
    query
}

fn skip_token_whitespace(tokens: &[Token], index: &mut usize) {
    while matches!(tokens.get(*index), Some(Token::Whitespace)) {
        *index += 1;
    }
}

/// Collect the tokens inside a parenthesized group whose opening parenthesis
/// was already consumed. Returns the inner tokens and the index after the
/// matching `)`.
fn take_parenthesized(tokens: &[Token], start: usize) -> (Vec<Token>, usize) {
    let mut depth = 1usize;
    let mut inner = Vec::new();
    let mut i = start;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Function(_) | Token::LParen => {
                depth += 1;
                inner.push(tokens[i].clone());
            }
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return (inner, i + 1);
                }
                inner.push(Token::RParen);
            }
            token => inner.push(token.clone()),
        }
        i += 1;
    }
    (inner, i)
}

fn parse_media_condition_tokens(tokens: &[Token]) -> Option<MediaCondition> {
    let tokens = trim_tokens(tokens);
    if tokens.is_empty() {
        return None;
    }

    if let Some(colon) = find_top_level(tokens, |token| matches!(token, Token::Colon)) {
        let name = token_name_text(&tokens[..colon]).to_ascii_lowercase();
        let value = trim_tokens(&tokens[colon + 1..]);
        let (kind, feature) = if let Some(rest) = name.strip_prefix("min-") {
            (MediaKind::Min, rest.to_owned())
        } else if let Some(rest) = name.strip_prefix("max-") {
            (MediaKind::Max, rest.to_owned())
        } else {
            (MediaKind::Exact, name)
        };
        return build_media_condition(&feature, kind, value);
    }

    // Range syntax: `(width > 600px)`, `(600px <= width)`.
    let (operator_index, operator, value_start) = find_range_operator(tokens)?;
    let left = trim_tokens(&tokens[..operator_index]);
    let right = trim_tokens(&tokens[value_start..]);
    let left_name = token_name_text(left).to_ascii_lowercase();
    let right_name = token_name_text(right).to_ascii_lowercase();
    let (feature, kind, value) = if is_media_feature_name(&left_name) {
        (left_name, range_kind(operator, false), right)
    } else if is_media_feature_name(&right_name) {
        (right_name, range_kind(operator, true), left)
    } else {
        return None;
    };
    build_media_condition(&feature, kind, value)
}

fn build_media_condition(
    feature: &str,
    kind: MediaKind,
    value_tokens: &[Token],
) -> Option<MediaCondition> {
    let components = parse_component_values(value_tokens);
    let values = significant(&components);
    match feature {
        "width" | "height" => {
            let length = match values.as_slice() {
                [single] => parse_length(single),
                _ => None,
            }?;
            if length.is_auto() {
                return None;
            }
            Some(MediaCondition {
                feature: if feature == "width" {
                    MediaFeature::Width
                } else {
                    MediaFeature::Height
                },
                kind,
                value: 0.0,
                length: Some(length),
            })
        }
        "aspect-ratio" => {
            let value = parse_media_ratio(&values)?;
            Some(MediaCondition {
                feature: MediaFeature::AspectRatio,
                kind,
                value,
                length: None,
            })
        }
        "orientation" => {
            let keyword = ident(values.first()?)?.to_ascii_lowercase();
            let value = match keyword.as_str() {
                "portrait" => 1.0,
                "landscape" => 2.0,
                _ => return None,
            };
            Some(MediaCondition {
                feature: MediaFeature::Orientation,
                kind: MediaKind::Exact,
                value,
                length: None,
            })
        }
        "prefers-color-scheme" => {
            let keyword = ident(values.first()?)?.to_ascii_lowercase();
            let value = match keyword.as_str() {
                "light" => 1.0,
                "dark" => 0.0,
                _ => return None,
            };
            Some(MediaCondition {
                feature: MediaFeature::ColorScheme,
                kind: MediaKind::Exact,
                value,
                length: None,
            })
        }
        _ => None,
    }
}

fn parse_media_ratio(values: &[&ComponentValue]) -> Option<f32> {
    match values {
        [single] => number(single),
        [width, ComponentValue::Delim('/'), height] => {
            let width = number(width)?;
            let height = number(height)?;
            if height == 0.0 {
                return None;
            }
            Some(width / height)
        }
        _ => None,
    }
}

fn is_media_feature_name(name: &str) -> bool {
    matches!(
        name,
        "width" | "height" | "aspect-ratio" | "orientation" | "prefers-color-scheme"
    )
}

fn range_kind(operator: &str, inverted: bool) -> MediaKind {
    let effective = if inverted {
        match operator {
            "<" => ">",
            ">" => "<",
            "<=" => ">=",
            ">=" => "<=",
            other => other,
        }
    } else {
        operator
    };
    match effective {
        ">" | ">=" => MediaKind::Min,
        "<" | "<=" => MediaKind::Max,
        _ => MediaKind::Exact,
    }
}

fn trim_tokens(tokens: &[Token]) -> &[Token] {
    let mut start = 0usize;
    let mut end = tokens.len();
    while start < end && matches!(tokens[start], Token::Whitespace) {
        start += 1;
    }
    while end > start && matches!(tokens[end - 1], Token::Whitespace) {
        end -= 1;
    }
    &tokens[start..end]
}

fn find_top_level(tokens: &[Token], predicate: impl Fn(&Token) -> bool) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Function(_) | Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && predicate(token) => return Some(index),
            _ => {}
        }
    }
    None
}

/// Locate a top-level range comparison operator, returning its index, the
/// operator text (including a trailing `=`) and the index just past it.
fn find_range_operator(tokens: &[Token]) -> Option<(usize, &'static str, usize)> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Function(_) | Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Delim(op @ ('<' | '>' | '=')) if depth == 0 => {
                let mut operator = match op {
                    '<' => "<",
                    '>' => ">",
                    _ => "=",
                };
                let mut next = index + 1;
                if *op != '=' && matches!(tokens.get(next), Some(Token::Delim('='))) {
                    operator = if *op == '<' { "<=" } else { ">=" };
                    next += 1;
                }
                return Some((index, operator, next));
            }
            _ => {}
        }
    }
    None
}

fn token_name_text(tokens: &[Token]) -> String {
    let mut out = String::new();
    for token in tokens {
        if let Token::Ident(name) = token {
            out.push_str(name);
        }
    }
    out
}

fn parse_namespace_declaration(tokens: &[Token]) -> Option<NamespaceDeclaration> {
    let mut prefix = None;
    let mut url = None;
    for token in tokens {
        match token {
            Token::Whitespace => {}
            Token::Ident(name) if prefix.is_none() && url.is_none() => {
                prefix = Some(name.clone());
            }
            Token::StringLiteral(value) | Token::Url(value) => url = Some(value.clone()),
            _ => {}
        }
    }
    let url = url?;
    if url.trim().is_empty() {
        return None;
    }
    Some(NamespaceDeclaration { prefix, url })
}

fn namespace_selector_for_url(url: &str) -> NamespaceSelector {
    match url.trim() {
        "http://www.w3.org/1999/xhtml" => NamespaceSelector::Html,
        "http://www.w3.org/2000/svg" => NamespaceSelector::Svg,
        "http://www.w3.org/1998/Math/MathML" | "http://www.w3.org/1998/math/mathml" => {
            NamespaceSelector::MathMl
        }
        _ => NamespaceSelector::Never,
    }
}

/// Build a [`FontFaceRule`] from `@font-face` declarations. Returns `None`
/// for a malformed block (missing/empty `font-family`); such blocks are
/// skipped without disturbing the rules that follow.
fn build_font_face_rule(declarations: &[Declaration]) -> Option<FontFaceRule> {
    let mut family = String::new();
    let mut srcs: Vec<FontFaceSource> = Vec::new();
    let mut weight = 400u16;
    let mut weight_max = None;
    let mut style = "normal".to_owned();
    let mut stretch = None;

    for declaration in declarations {
        match declaration.name.as_str() {
            "font-family" => {
                family = descriptor_text(&declaration.value);
            }
            "src" => {
                srcs = parse_font_face_srcs(&declaration.value);
            }
            "font-weight" => {
                let numbers: Vec<u16> = significant(&declaration.value)
                    .iter()
                    .filter_map(|value| number(value))
                    .map(|n| n.clamp(1.0, 1000.0) as u16)
                    .collect();
                if !numbers.is_empty() {
                    weight = numbers[0];
                    weight_max = numbers.get(1).copied();
                } else if let Some(keyword) = significant(&declaration.value)
                    .iter()
                    .find_map(|value| ident(value))
                {
                    weight = match keyword.to_ascii_lowercase().as_str() {
                        "bold" | "bolder" => 700,
                        "lighter" => 300,
                        _ => 400,
                    };
                }
            }
            "font-style" => {
                if let Some(keyword) = significant(&declaration.value)
                    .iter()
                    .find_map(|value| ident(value))
                {
                    style = keyword.to_ascii_lowercase();
                }
            }
            "font-stretch" => {
                let text = descriptor_text(&declaration.value);
                if !text.is_empty() {
                    stretch = Some(text);
                }
            }
            _ => {}
        }
    }

    let family = family
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_owned();
    if family.is_empty() {
        return None;
    }
    Some(FontFaceRule {
        family,
        srcs,
        weight,
        weight_max,
        style,
        stretch,
    })
}

/// Text of a descriptor value: quoted strings verbatim, other components
/// joined with single spaces (unquoted multi-word family names).
fn descriptor_text(values: &[ComponentValue]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for value in significant(values) {
        match value {
            ComponentValue::StringLiteral(text) => parts.push(text.clone()),
            ComponentValue::Ident(text) => parts.push(text.clone()),
            ComponentValue::Number(n) => parts.push(format_number(*n)),
            ComponentValue::Percentage(n) => parts.push(format!("{}%", format_number(*n))),
            ComponentValue::Dimension { value, unit } => {
                parts.push(format!("{}{}", format_number(*value), unit))
            }
            ComponentValue::Function { args, .. } => {
                let inner = descriptor_text(args);
                if !inner.is_empty() {
                    parts.push(inner);
                }
            }
            _ => {}
        }
    }
    parts.join(" ")
}

/// Parse a `src` descriptor value into ordered sources. `url(...)` (quoted
/// and unquoted) and `local(...)` are recognised; a following `format(...)`
/// is attached to the preceding URL source.
fn parse_font_face_srcs(values: &[ComponentValue]) -> Vec<FontFaceSource> {
    let mut srcs: Vec<FontFaceSource> = Vec::new();
    for value in values {
        match value {
            ComponentValue::Url(url) => {
                srcs.push(FontFaceSource::Url {
                    url: url.trim().to_owned(),
                    format: None,
                });
            }
            ComponentValue::Function { name, args } if name.eq_ignore_ascii_case("url") => {
                let url = descriptor_text(args);
                if !url.is_empty() {
                    srcs.push(FontFaceSource::Url { url, format: None });
                }
            }
            ComponentValue::Function { name, args } if name.eq_ignore_ascii_case("local") => {
                let local = descriptor_text(args);
                if !local.is_empty() {
                    srcs.push(FontFaceSource::Local(local));
                }
            }
            ComponentValue::Function { name, args } if name.eq_ignore_ascii_case("format") => {
                let hint = descriptor_text(args);
                if let Some(FontFaceSource::Url { format, .. }) = srcs.last_mut()
                    && format.is_none()
                    && !hint.is_empty()
                {
                    *format = Some(hint);
                }
            }
            _ => {}
        }
    }
    srcs
}

fn parse_supports_prelude(tokens: &[Token]) -> SupportsCondition {
    parse_supports_text(tokens_to_text(tokens).trim())
}

fn parse_supports_text(input: &str) -> SupportsCondition {
    let input = strip_outer_parens(input);
    let lower = input.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("not ") {
        let offset = input.len() - rest.len();
        return SupportsCondition::Not(Box::new(parse_supports_text(&input[offset..])));
    }
    if let Some(parts) = split_top_level_word(input, "or") {
        return SupportsCondition::Or(parts.into_iter().map(parse_supports_text).collect());
    }
    if let Some(parts) = split_top_level_word(input, "and") {
        return SupportsCondition::And(parts.into_iter().map(parse_supports_text).collect());
    }
    if let Some((name, value)) = input.split_once(':') {
        let declarations = parse_declaration_list(&format!("{}:{};", name, value));
        if let Some(declaration) = declarations.into_iter().next()
            && !declaration.name.is_empty()
        {
            return SupportsCondition::Declaration {
                name: declaration.name,
                value: declaration.value,
            };
        }
    }
    SupportsCondition::Never
}

fn strip_outer_parens(mut input: &str) -> &str {
    loop {
        let trimmed = input.trim();
        if !trimmed.starts_with('(') || !trimmed.ends_with(')') {
            return trimmed;
        }
        let mut depth = 0usize;
        let mut wraps = true;
        for (index, ch) in trimmed.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && index + 1 < trimmed.len() {
                        wraps = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !wraps {
            return trimmed;
        }
        input = &trimmed[1..trimmed.len() - 1];
    }
}

fn split_top_level_word<'a>(input: &'a str, word: &str) -> Option<Vec<&'a str>> {
    let lower = input.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut depth = 0usize;
    let mut last = 0usize;
    let mut parts = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0
            && lower[index..].starts_with(word)
            && index > 0
            && bytes[index - 1] == b' '
            && bytes.get(index + word.len()) == Some(&b' ')
        {
            parts.push(input[last..index - 1].trim());
            last = index + word.len() + 1;
            index = last;
            continue;
        }
        index += 1;
    }
    if parts.is_empty() {
        None
    } else {
        parts.push(input[last..].trim());
        Some(parts)
    }
}
