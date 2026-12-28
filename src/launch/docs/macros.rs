//! A small, source-only macro_rules interpreter. Cached rules contain no spans
//! or token streams: files may be reused on a different indexing thread.

use std::collections::HashMap;
use std::sync::Arc;

use proc_macro2::{Delimiter, Ident, Spacing, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::parse::{ParseStream, Parser, discouraged::Speculative};

pub const MAX_DEPTH: usize = 8;
pub const MAX_BYTES: usize = 64 * 1024;
const MAX_NESTING: usize = 32;
// A crate may contain many small calls to the same expensive definition.
const MAX_CRATE_WORK: usize = 32 * 1024 * 1024;

/// Shared by *all* descendants of a source invocation, including sibling calls.
/// Fuel also bounds failed arm matches and repetitions producing no tokens.
pub struct Budget {
    bytes: usize,
    fuel: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            bytes: MAX_BYTES,
            fuel: 4 * MAX_BYTES,
        }
    }
}

impl Budget {
    fn spend(&mut self, amount: usize) -> Option<()> {
        self.fuel = self.fuel.checked_sub(amount)?;
        Some(())
    }

    fn write(&mut self, output: &mut String, text: &str) -> Option<()> {
        self.bytes = self.bytes.checked_sub(text.len())?;
        output.push_str(text);
        Some(())
    }
}

#[derive(Default)]
pub struct Scope {
    modules: Vec<HashMap<String, Arc<Rules>>>,
    exported: HashMap<String, Arc<Rules>>,
    work: usize,
}

impl Scope {
    pub fn enter(&mut self) {
        self.modules.push(HashMap::new());
    }

    pub fn leave(&mut self) {
        self.modules.pop();
    }

    pub fn define(&mut self, name: &str, rules: &Arc<Rules>, exported: bool) {
        if self.modules.is_empty() {
            self.enter();
        }
        self.modules
            .last_mut()
            .unwrap()
            .insert(name.to_owned(), rules.clone());
        if exported {
            self.exported.insert(name.to_owned(), rules.clone());
        }
    }

    pub fn expand(
        &mut self,
        name: &str,
        args: &str,
        depth: usize,
        budget: &mut Budget,
    ) -> Option<TokenStream> {
        if depth >= MAX_DEPTH || self.work >= MAX_CRATE_WORK {
            return None;
        }
        if depth == 0 {
            *budget = Budget::default();
        }
        let rules = if let Some(name) = name.strip_prefix("crate::") {
            self.exported.get(name)
        } else {
            self.modules
                .iter()
                .rev()
                .find_map(|module| module.get(name))
        };
        let before = budget.fuel + budget.bytes;
        let result = if let Some(rules) = rules {
            rules.expand(args, budget)
        } else if name.starts_with("cfg_") {
            // Preserve item wrappers even when their definitions aren't available.
            budget.bytes = budget.bytes.checked_sub(args.len())?;
            args.parse().ok()
        } else {
            None
        };
        self.work += 1 + before - budget.fuel - budget.bytes;
        result
    }
}

// Bound group nesting before formatting arguments or handing substituted
// tokens to syn. Template nesting alone does not bound captured token trees.
pub fn shallow(tokens: TokenStream) -> bool {
    fn check(tokens: TokenStream, depth: usize) -> bool {
        depth <= MAX_NESTING
            && tokens.into_iter().all(|token| match token {
                TokenTree::Group(g) => check(g.stream(), depth + 1),
                _ => true,
            })
    }
    check(tokens, 0)
}

pub struct Rules(Vec<Arm>);

struct Arm {
    pattern: Vec<Node>,
    template: Vec<Node>,
}

enum Node {
    Token(String),
    Group(Delimiter, Vec<Node>),
    Variable(String, String),
    Repeat {
        body: Vec<Node>,
        separator: Option<String>,
        op: char,
    },
}

fn punct(token: &TokenTree, ch: char) -> bool {
    matches!(token, TokenTree::Punct(p) if p.as_char() == ch)
}

// Preserve joint punctuation (including lifetimes and ::) even when a sequence
// of tt captures is transcribed one token at a time.
fn spelling(token: &TokenTree) -> String {
    let mut text = token.to_string();
    if !matches!(token, TokenTree::Punct(p) if p.spacing() == Spacing::Joint) {
        text.push(' ');
    }
    text
}

fn nodes(tokens: TokenStream, pattern: bool, depth: usize) -> Option<Vec<Node>> {
    if depth > MAX_NESTING {
        return None;
    }
    let mut input = tokens.into_iter();
    let mut result = Vec::new();
    while let Some(token) = input.next() {
        let node = match token {
            TokenTree::Group(g) => {
                Node::Group(g.delimiter(), nodes(g.stream(), pattern, depth + 1)?)
            }
            t if punct(&t, '$') => match input.next()? {
                TokenTree::Ident(id) => {
                    let fragment = if pattern {
                        if !punct(&input.next()?, ':') {
                            return None;
                        }
                        input.next()?.to_string()
                    } else {
                        String::new()
                    };
                    Node::Variable(id.to_string(), fragment)
                }
                TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis => {
                    let mut token = input.next()?;
                    let separator = if matches!(&token, TokenTree::Punct(p) if matches!(p.as_char(), '*' | '+' | '?'))
                    {
                        None
                    } else {
                        let sep = spelling(&token);
                        token = input.next()?;
                        Some(sep)
                    };
                    let TokenTree::Punct(op) = token else {
                        return None;
                    };
                    if !matches!(op.as_char(), '*' | '+' | '?') {
                        return None;
                    }
                    Node::Repeat {
                        body: nodes(g.stream(), pattern, depth + 1)?,
                        separator,
                        op: op.as_char(),
                    }
                }
                _ => return None,
            },
            t => Node::Token(spelling(&t)),
        };
        result.push(node);
    }
    Some(result)
}

impl Rules {
    pub fn parse(tokens: TokenStream) -> Self {
        let mut arms = Vec::new();
        let mut tokens = tokens.into_iter();
        while let Some(token) = tokens.next() {
            if punct(&token, ';') || punct(&token, ',') {
                continue;
            }
            let TokenTree::Group(pattern) = token else {
                break;
            };
            if !tokens.next().is_some_and(|t| punct(&t, '='))
                || !tokens.next().is_some_and(|t| punct(&t, '>'))
            {
                break;
            }
            let Some(TokenTree::Group(template)) = tokens.next() else {
                break;
            };
            if let Some(pattern) = nodes(pattern.stream(), true, 0)
                && let Some(template) = nodes(template.stream(), false, 0)
            {
                arms.push(Arm { pattern, template });
            }
        }
        Self(arms)
    }

    fn expand(&self, args: &str, budget: &mut Budget) -> Option<TokenStream> {
        let input = args.parse::<TokenStream>().ok()?;
        for arm in &self.0 {
            budget.spend(args.len() + 1)?;
            let parse = |input: ParseStream<'_>| {
                let mut bindings = Bindings::new();
                match_nodes(&arm.pattern, input, &mut bindings, budget)
                    .ok_or_else(|| input.error("macro pattern mismatch"))?;
                Ok(bindings)
            };
            // Parser::parse2 also requires that the entire argument list match.
            if let Ok(bindings) = parse.parse2(input.clone()) {
                let mut output = String::new();
                emit(
                    &arm.template,
                    &bindings,
                    &mut Vec::new(),
                    budget,
                    &mut output,
                )?;
                return output.parse().ok();
            }
        }
        None
    }
}

// A capture has one sequence level per enclosing matcher repetition, including
// empty sequences. This preserves the shape of ragged nested repetitions.
type Bindings<'a> = HashMap<&'a str, Capture>;

enum Capture {
    Single(String),
    Many(Vec<Capture>),
}

impl Capture {
    fn at(&self, indices: &[usize]) -> Option<&Self> {
        let mut current = self;
        for &i in indices {
            let Self::Many(values) = current else { break };
            current = values.get(i)?;
        }
        Some(current)
    }
}

fn variables<'a>(
    nodes: &'a [Node],
    budget: &mut Budget,
    visit: &mut impl FnMut(&'a str) -> Option<()>,
) -> Option<()> {
    for node in nodes {
        budget.spend(1)?;
        match node {
            Node::Variable(name, _) => visit(name)?,
            Node::Group(_, body) | Node::Repeat { body, .. } => variables(body, budget, visit)?,
            Node::Token(_) => {}
        }
    }
    Some(())
}

fn literal(input: ParseStream<'_>, text: &str) -> Option<()> {
    let token = input.parse::<TokenTree>().ok()?;
    (!matches!(token, TokenTree::Group(_)) && token.to_string() == text.trim_end()).then_some(())
}

fn match_nodes<'a>(
    nodes: &'a [Node],
    input: ParseStream<'_>,
    bindings: &mut Bindings<'a>,
    budget: &mut Budget,
) -> Option<()> {
    for node in nodes {
        budget.spend(1)?;
        match node {
            Node::Token(text) => literal(input, text)?,
            Node::Group(delimiter, body) => {
                let TokenTree::Group(group) = input.parse::<TokenTree>().ok()? else {
                    return None;
                };
                if *delimiter != group.delimiter() {
                    return None;
                }
                let parse = |input: ParseStream<'_>| {
                    match_nodes(body, input, bindings, budget)
                        .ok_or_else(|| input.error("macro group mismatch"))
                };
                parse.parse2(group.stream()).ok()?;
            }
            Node::Variable(name, kind) => {
                let value = fragment(input, kind)?;
                budget.spend(value.len())?;
                bindings.insert(name, Capture::Single(value));
            }
            Node::Repeat {
                body,
                separator,
                op,
            } => {
                variables(body, budget, &mut |name| {
                    bindings.insert(name, Capture::Many(Vec::new()));
                    Some(())
                })?;
                let mut matched = false;
                while !input.is_empty() {
                    let fork = input.fork();
                    if matched
                        && let Some(sep) = separator
                        && literal(&fork, sep).is_none()
                    {
                        break;
                    }
                    let start = fork.cursor();
                    let mut iteration = Bindings::new();
                    if match_nodes(body, &fork, &mut iteration, budget).is_none()
                        || fork.cursor() == start
                    {
                        break;
                    }
                    for (name, value) in iteration {
                        let Capture::Many(values) = bindings.get_mut(name)? else {
                            return None;
                        };
                        values.push(value);
                    }
                    input.advance_to(&fork);
                    matched = true;
                    if *op == '?' {
                        break;
                    }
                }
                if *op == '+' && !matched {
                    return None;
                }
            }
        }
    }
    Some(())
}

// proc_macro2 splits lifetimes and compound operators into multiple token
// trees. A declarative macro sees each of these as a single tt.
fn token_tree(input: ParseStream<'_>) -> Option<()> {
    if input.peek(syn::Lifetime) {
        input.parse::<syn::Lifetime>().ok()?;
        return Some(());
    }
    let TokenTree::Punct(mut p) = input.parse::<TokenTree>().ok()? else {
        return Some(());
    };
    let mut op = p.as_char().to_string();
    while p.spacing() == Spacing::Joint
        && let Some((next, _)) = input.cursor().punct()
    {
        op.push(next.as_char());
        if !matches!(
            op.as_str(),
            "::" | "=>"
                | "->"
                | "=="
                | "!="
                | "<="
                | ">="
                | "&&"
                | "||"
                | "+="
                | "-="
                | "*="
                | "/="
                | "%="
                | "^="
                | "&="
                | "|="
                | "<<"
                | ">>"
                | "<<="
                | ">>="
                | ".."
                | "..."
                | "..="
        ) {
            break;
        }
        input.parse::<TokenTree>().ok()?;
        p = next;
    }
    Some(())
}

// Let syn determine fragment boundaries (e.g. commas inside types and closure
// parameters). Capture the original tokens, not a pretty-printed AST.
fn fragment(input: ParseStream<'_>, kind: &str) -> Option<String> {
    let mut start = input.cursor();
    match kind {
        "ident" => {
            input.call(Ident::parse_any).ok()?;
        }
        "ty" => {
            input.parse::<syn::Type>().ok()?;
        }
        "expr" | "expr_2021" => {
            input.parse::<syn::Expr>().ok()?;
        }
        "path" => {
            input.parse::<syn::Path>().ok()?;
        }
        "vis" => {
            input.parse::<syn::Visibility>().ok()?;
        }
        "meta" => {
            input.parse::<syn::Meta>().ok()?;
        }
        "literal" => {
            input.parse::<syn::Lit>().ok()?;
        }
        "tt" => token_tree(input)?,
        "item" => {
            input.parse::<syn::Item>().ok()?;
        }
        "block" => {
            input.parse::<syn::Block>().ok()?;
        }
        "pat" => {
            input.call(syn::Pat::parse_multi_with_leading_vert).ok()?;
        }
        "pat_param" => {
            input.call(syn::Pat::parse_single).ok()?;
        }
        "stmt" => {
            let fork = input.fork();
            if let Ok(stmt) = fork.parse::<syn::Stmt>() {
                // Unlike syn's Stmt, a stmt fragment excludes a trailing
                // semicolon unless the statement is itself an item.
                while input.cursor() != fork.cursor() {
                    if !matches!(stmt, syn::Stmt::Item(_)) && input.peek(syn::Token![;]) {
                        break;
                    }
                    input.parse::<TokenTree>().ok()?;
                }
            } else {
                input.parse::<syn::Expr>().ok()?;
            }
        }
        "lifetime" => {
            input.parse::<syn::Lifetime>().ok()?;
        }
        _ => return None,
    }
    let mut text = String::new();
    while start != input.cursor() {
        let (token, next) = start.token_tree()?;
        text.push_str(&spelling(&token));
        start = next;
    }
    Some(text)
}

fn emit(
    nodes: &[Node],
    bindings: &Bindings<'_>,
    indices: &mut Vec<usize>,
    budget: &mut Budget,
    output: &mut String,
) -> Option<()> {
    for node in nodes {
        budget.spend(1)?;
        match node {
            Node::Token(text) => budget.write(output, text)?,
            Node::Group(delimiter, body) => {
                let (open, close) = match delimiter {
                    Delimiter::Parenthesis => ("(", ") "),
                    Delimiter::Brace => ("{", "} "),
                    Delimiter::Bracket => ("[", "] "),
                    Delimiter::None => ("", ""),
                };
                budget.write(output, open)?;
                emit(body, bindings, indices, budget, output)?;
                budget.write(output, close)?;
            }
            Node::Variable(name, _) => {
                if let Some(value) = bindings.get(name.as_str()) {
                    let Capture::Single(text) = value.at(indices)? else {
                        return None;
                    };
                    budget.write(output, text)?;
                } else {
                    // Preserve metavariables belonging to nested macro definitions.
                    if name != "crate" {
                        budget.write(output, "$")?;
                    }
                    budget.write(output, name)?;
                    budget.write(output, " ")?;
                }
            }
            Node::Repeat {
                body,
                separator,
                op,
            } => {
                let mut length = None;
                variables(body, budget, &mut |name| {
                    if let Some(value) = bindings.get(name)
                        && let Capture::Many(values) = value.at(indices)?
                        && length
                            .replace(values.len())
                            .is_some_and(|n| n != values.len())
                    {
                        return None;
                    }
                    Some(())
                })?;
                let n = length?;
                if (*op == '+' && n == 0) || (*op == '?' && n > 1) {
                    return None;
                }
                for i in 0..n {
                    if i != 0
                        && let Some(sep) = separator
                    {
                        budget.write(output, sep)?;
                    }
                    indices.push(i);
                    emit(body, bindings, indices, budget, output)?;
                    indices.pop();
                }
            }
        }
    }
    Some(())
}
