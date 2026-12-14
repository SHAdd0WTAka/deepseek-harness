//! Rust workflow script engine and `workflow` tool. Executes a practical
//! JavaScript subset (const/let/var, functions/arrow functions, template
//! literals, arrays/objects, await, top-level return) with the documented
//! orchestration hooks `agent`, `pipeline`, `parallel`, `phase`, `log`, `args`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::registry::object_schema;

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Template(String),
    Ident(String),
    Punct(String),
    Eof,
}

fn tokenize(src: &str) -> Result<Vec<Tok>> {
    let mut toks = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c == '\'' || c == '"' {
            let quote = c;
            i += 1;
            let mut out = String::new();
            while i < chars.len() && chars[i] != quote {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    let esc = chars[i];
                    out.push(match esc {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '\\' => '\\',
                        '\'' => '\'',
                        '"' => '"',
                        '`' => '`',
                        '$' => '$',
                        other => other,
                    });
                } else {
                    out.push(chars[i]);
                }
                i += 1;
            }
            if i >= chars.len() {
                return Err(HarnessError::new("WORKFLOW_SYNTAX", "unterminated string literal"));
            }
            i += 1;
            toks.push(Tok::Str(out));
            continue;
        }
        if c == '`' {
            i += 1;
            let mut raw = String::new();
            let mut depth = 0i32;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '\\' && i + 1 < chars.len() {
                    raw.push(ch);
                    raw.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    depth += 1;
                    raw.push_str("${");
                    i += 2;
                    continue;
                }
                if ch == '}' && depth > 0 {
                    depth -= 1;
                    raw.push('}');
                    i += 1;
                    continue;
                }
                if ch == '`' && depth == 0 {
                    break;
                }
                raw.push(ch);
                i += 1;
            }
            if i >= chars.len() {
                return Err(HarnessError::new("WORKFLOW_SYNTAX", "unterminated template literal"));
            }
            i += 1;
            toks.push(Tok::Template(raw));
            continue;
        }
        if c.is_ascii_digit()
            || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
        {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                i += 1;
                if i < chars.len() && (chars[i] == '+' || chars[i] == '-') {
                    i += 1;
                }
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let s: String = chars[start..i].iter().collect();
            let n: f64 = s.parse().map_err(|_| HarnessError::new("WORKFLOW_SYNTAX", format!("invalid number {s}")))?;
            toks.push(Tok::Num(n));
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            toks.push(Tok::Ident(chars[start..i].iter().collect()));
            continue;
        }
        // Multi-character operators.
        let three: String = chars[i..(i + 3).min(chars.len())].iter().collect();
        if matches!(three.as_str(), "===" | "!==" | "=>" | "...") {
            if three == "===" || three == "!==" {
                toks.push(Tok::Punct(three));
                i += 3;
                continue;
            }
        }
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        if matches!(
            two.as_str(),
            "=>" | "==" | "!=" | "<=" | ">=" | "&&" | "||" | "??" | "+=" | "-=" | "++" | "--" | "?."
        ) {
            if two == "=>" {
                // handled as punct
            }
            toks.push(Tok::Punct(two));
            i += 2;
            continue;
        }
        if "(){}[];,:?+-*/%<>=!.".contains(c) {
            toks.push(Tok::Punct(c.to_string()));
            i += 1;
            continue;
        }
        return Err(HarnessError::new(
            "WORKFLOW_SYNTAX",
            format!("unexpected character '{c}' in workflow script"),
        ));
    }
    toks.push(Tok::Eof);
    Ok(toks)
}

#[derive(Clone, Debug)]
enum Stmt {
    Var(String, Expr),
    Return(Option<Expr>),
    Expr(Expr),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    ForOf(String, Expr, Vec<Stmt>),
    Block(Vec<Stmt>),
}

#[derive(Clone, Debug)]
enum Expr {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Template(String),
    Ident(String),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
    Unary(String, Box<Expr>),
    Binary(String, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    Member(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Assign(String, String, Box<Expr>), // name, op, expr
    Arrow(Vec<String>, Vec<Stmt>),
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn new(src: &str) -> Result<Self> {
        Ok(Self {
            toks: tokenize(src)?,
            pos: 0,
        })
    }

    fn peek(&self) -> &Tok {
        self.toks.get(self.pos).unwrap_or(&Tok::Eof)
    }

    fn peek_at(&self, offset: usize) -> &Tok {
        self.toks.get(self.pos + offset).unwrap_or(&Tok::Eof)
    }

    fn bump(&mut self) -> Tok {
        let t = self.peek().clone();
        if !matches!(t, Tok::Eof) {
            self.pos += 1;
        }
        t
    }

    fn eat_punct(&mut self, p: &str) -> bool {
        if matches!(self.peek(), Tok::Punct(s) if s == p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, p: &str) -> Result<()> {
        if self.eat_punct(p) {
            Ok(())
        } else {
            Err(HarnessError::new(
                "WORKFLOW_SYNTAX",
                format!("expected '{p}', got {:?}", self.peek()),
            ))
        }
    }

    fn eat_ident(&mut self, ident: &str) -> bool {
        if matches!(self.peek(), Tok::Ident(s) if s == ident) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_ident(&mut self) -> Result<String> {
        match self.bump() {
            Tok::Ident(s) => Ok(s),
            other => Err(HarnessError::new(
                "WORKFLOW_SYNTAX",
                format!("expected identifier, got {other:?}"),
            )),
        }
    }

    fn parse_program(&mut self) -> Result<Vec<Stmt>> {
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Tok::Eof) {
            if self.eat_punct(";") {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt> {
        if self.eat_punct(";") {
            return Ok(Stmt::Block(Vec::new()));
        }
        if let Tok::Ident(word) = self.peek().clone() {
            match word.as_str() {
                "const" | "let" | "var" => {
                    self.bump();
                    let name = self.expect_ident()?;
                    self.expect_punct("=")?;
                    let expr = self.parse_expr()?;
                    self.eat_punct(";");
                    return Ok(Stmt::Var(name, expr));
                }
                "return" => {
                    self.bump();
                    let is_end = match self.peek() {
                        Tok::Eof => true,
                        Tok::Punct(p) if p == ";" || p == "}" => true,
                        _ => false,
                    };
                    let value = if is_end { None } else { Some(self.parse_expr()?) };
                    self.eat_punct(";");
                    return Ok(Stmt::Return(value));
                }
                "if" => {
                    self.bump();
                    self.expect_punct("(")?;
                    let cond = self.parse_expr()?;
                    self.expect_punct(")")?;
                    let then = Box::new(self.parse_stmt()?);
                    let otherwise = if self.eat_ident("else") {
                        Some(Box::new(self.parse_stmt()?))
                    } else {
                        None
                    };
                    return Ok(Stmt::If(cond, then, otherwise));
                }
                "for" => {
                    self.bump();
                    self.expect_punct("(")?;
                    if matches!(self.peek(), Tok::Ident(s) if matches!(s.as_str(), "const" | "let" | "var")) {
                        self.bump();
                    }
                    let var = self.expect_ident()?;
                    if !self.eat_ident("of") {
                        return Err(HarnessError::new("WORKFLOW_SYNTAX", "expected 'of' in for loop"));
                    }
                    let iter = self.parse_expr()?;
                    self.expect_punct(")")?;
                    let body = match self.parse_stmt()? {
                        Stmt::Block(stmts) => stmts,
                        other => vec![other],
                    };
                    return Ok(Stmt::ForOf(var, iter, body));
                }
                "function" => {
                    self.bump();
                    let name = self.expect_ident()?;
                    self.expect_punct("(")?;
                    let params = self.parse_params(")")?;
                    let body = self.parse_block_stmts()?;
                    return Ok(Stmt::Var(
                        name,
                        Expr::Arrow(params, body),
                    ));
                }
                "async" => {
                    if matches!(self.peek_at(1), Tok::Ident(s) if s == "function") {
                        self.bump();
                        return self.parse_stmt();
                    }
                }
                _ => {}
            }
        }
        if matches!(self.peek(), Tok::Punct(p) if p == "{") {
            let body = self.parse_block_stmts()?;
            return Ok(Stmt::Block(body));
        }
        let expr = self.parse_expr()?;
        self.eat_punct(";");
        Ok(Stmt::Expr(expr))
    }

    fn parse_block_stmts(&mut self) -> Result<Vec<Stmt>> {
        self.expect_punct("{")?;
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Tok::Eof) && !self.eat_punct("}") {
            if self.eat_punct(";") {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    fn parse_params(&mut self, close: &str) -> Result<Vec<String>> {
        let mut params = Vec::new();
        if self.eat_punct(close) {
            return Ok(params);
        }
        loop {
            params.push(self.expect_ident()?);
            if self.eat_punct(close) {
                break;
            }
            self.expect_punct(",")?;
        }
        Ok(params)
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_assignment()
    }

    fn parse_assignment(&mut self) -> Result<Expr> {
        if let Tok::Ident(name) = self.peek().clone() {
            if let Tok::Punct(op) = self.peek_at(1).clone() {
                if op == "=" || op == "+=" || op == "-=" {
                    self.bump();
                    self.bump();
                    let value = self.parse_assignment()?;
                    return Ok(Expr::Assign(name, op, Box::new(value)));
                }
            }
        }
        self.parse_ternary()
    }

    fn parse_ternary(&mut self) -> Result<Expr> {
        let cond = self.parse_binary(0)?;
        if self.eat_punct("?") {
            let a = self.parse_expr()?;
            self.expect_punct(":")?;
            let b = self.parse_expr()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(a), Box::new(b)));
        }
        Ok(cond)
    }

    fn precedence(op: &str) -> Option<u8> {
        Some(match op {
            "??" => 1,
            "||" => 2,
            "&&" => 3,
            "==" | "!=" | "===" | "!==" => 4,
            "<" | ">" | "<=" | ">=" => 5,
            "+" | "-" => 6,
            "*" | "/" | "%" => 7,
            _ => return None,
        })
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let Tok::Punct(op) = self.peek().clone() else { break };
            let Some(prec) = Self::precedence(&op) else { break };
            if prec < min_prec {
                break;
            }
            self.bump();
            let right = self.parse_binary(prec + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn arrow_ahead(&self) -> bool {
        let start = if matches!(self.peek(), Tok::Ident(s) if s == "async") { self.pos + 1 } else { self.pos };
        match self.toks.get(start) {
            Some(Tok::Ident(_)) => matches!(self.toks.get(start + 1), Some(Tok::Punct(p)) if p == "=>"),
            Some(Tok::Punct(p)) if p == "(" => {
                let mut depth = 0i32;
                let mut idx = start;
                while let Some(tok) = self.toks.get(idx) {
                    match tok {
                        Tok::Punct(p) if p == "(" => depth += 1,
                        Tok::Punct(p) if p == ")" => {
                            depth -= 1;
                            if depth == 0 {
                                return matches!(self.toks.get(idx + 1), Some(Tok::Punct(p)) if p == "=>");
                            }
                        }
                        Tok::Eof => return false,
                        _ => {}
                    }
                    idx += 1;
                }
                false
            }
            _ => false,
        }
    }

    fn parse_arrow(&mut self) -> Result<Expr> {
        if self.eat_ident("async") {}
        let params = if matches!(self.peek(), Tok::Punct(p) if p == "(") {
            self.bump();
            self.parse_params(")")?
        } else {
            vec![self.expect_ident()?]
        };
        self.expect_punct("=>")?;
        let body = if matches!(self.peek(), Tok::Punct(p) if p == "{") {
            self.parse_block_stmts()?
        } else {
            let expr = self.parse_expr()?;
            vec![Stmt::Return(Some(expr))]
        };
        Ok(Expr::Arrow(params, body))
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.arrow_ahead() {
            return self.parse_arrow();
        }
        if let Tok::Ident(word) = self.peek().clone() {
            match word.as_str() {
                "await" => {
                    self.bump();
                    let inner = self.parse_unary()?;
                    return Ok(Expr::Unary("await".into(), Box::new(inner)));
                }
                "!" | "not" => {
                    self.bump();
                    let inner = self.parse_unary()?;
                    return Ok(Expr::Unary("!".into(), Box::new(inner)));
                }
                "typeof" => {
                    self.bump();
                    let inner = self.parse_unary()?;
                    return Ok(Expr::Unary("typeof".into(), Box::new(inner)));
                }
                _ => {}
            }
        }
        if matches!(self.peek(), Tok::Punct(p) if p == "-" || p == "+" || p == "!") {
            let op = match self.bump() {
                Tok::Punct(p) => p,
                _ => unreachable!(),
            };
            let inner = self.parse_unary()?;
            return Ok(Expr::Unary(op, Box::new(inner)));
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.eat_punct(".") || self.eat_punct("?.") {
                let name = match self.bump() {
                    Tok::Ident(s) => s,
                    other => {
                        return Err(HarnessError::new(
                            "WORKFLOW_SYNTAX",
                            format!("expected property name after '.', got {other:?}"),
                        ));
                    }
                };
                expr = Expr::Member(Box::new(expr), name);
            } else if self.eat_punct("[") {
                let idx = self.parse_expr()?;
                self.expect_punct("]")?;
                expr = Expr::Index(Box::new(expr), Box::new(idx));
            } else if self.eat_punct("(") {
                let mut args = Vec::new();
                if !self.eat_punct(")") {
                    loop {
                        args.push(self.parse_expr()?);
                        if self.eat_punct(")") {
                            break;
                        }
                        self.expect_punct(",")?;
                        if self.eat_punct(")") {
                            break;
                        }
                    }
                }
                expr = Expr::Call(Box::new(expr), args);
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.bump() {
            Tok::Num(n) => Ok(Expr::Num(n)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Template(s) => Ok(Expr::Template(s)),
            Tok::Ident(s) => match s.as_str() {
                "true" => Ok(Expr::Bool(true)),
                "false" => Ok(Expr::Bool(false)),
                "null" | "undefined" => Ok(Expr::Null),
                _ => Ok(Expr::Ident(s)),
            },
            Tok::Punct(p) if p == "(" => {
                let expr = self.parse_expr()?;
                self.expect_punct(")")?;
                Ok(expr)
            }
            Tok::Punct(p) if p == "[" => {
                let mut items = Vec::new();
                if !self.eat_punct("]") {
                    loop {
                        if self.eat_punct("]") {
                            break;
                        }
                        items.push(self.parse_expr()?);
                        if self.eat_punct("]") {
                            break;
                        }
                        self.expect_punct(",")?;
                    }
                }
                Ok(Expr::Array(items))
            }
            Tok::Punct(p) if p == "{" => {
                let mut entries = Vec::new();
                if !self.eat_punct("}") {
                    loop {
                        if self.eat_punct("}") {
                            break;
                        }
                        let key = match self.bump() {
                            Tok::Ident(s) => s,
                            Tok::Str(s) => s,
                            other => {
                                return Err(HarnessError::new(
                                    "WORKFLOW_SYNTAX",
                                    format!("expected object key, got {other:?}"),
                                ));
                            }
                        };
                        let value = if self.eat_punct(":") {
                            self.parse_expr()?
                        } else {
                            Expr::Ident(key.clone())
                        };
                        entries.push((key, value));
                        if self.eat_punct("}") {
                            break;
                        }
                        self.expect_punct(",")?;
                    }
                }
                Ok(Expr::Object(entries))
            }
            other => Err(HarnessError::new(
                "WORKFLOW_SYNTAX",
                format!("unexpected token {other:?}"),
            )),
        }
    }
}

type EnvRef = Arc<Mutex<HashMap<String, Val>>>;

#[derive(Clone)]
enum Val {
    Json(Value),
    Func(Arc<FuncVal>),
}

struct FuncVal {
    params: Vec<String>,
    body: Vec<Stmt>,
    env: EnvRef,
}

impl Val {
    fn json(&self) -> Value {
        match self {
            Val::Json(v) => v.clone(),
            Val::Func(_) => Value::Null,
        }
    }
    fn truthy(&self) -> bool {
        match self {
            Val::Json(Value::Null) => false,
            Val::Json(Value::Bool(b)) => *b,
            Val::Json(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
            Val::Json(Value::String(s)) => !s.is_empty(),
            Val::Func(_) => true,
            Val::Json(_) => true,
        }
    }
}

fn new_env(parent: Option<EnvRef>) -> EnvRef {
    Arc::new(Mutex::new(HashMap::new()))
        .tap_parent(parent)
}

trait TapParent {
    fn tap_parent(self, parent: Option<EnvRef>) -> EnvRef;
}
impl TapParent for Arc<Mutex<HashMap<String, Val>>> {
    fn tap_parent(self, _parent: Option<EnvRef>) -> EnvRef {
        // Parent chaining is implemented by copying bindings on function call
        // (closure snapshot) to keep the prototype compact.
        self
    }
}

fn env_get(env: &EnvRef, name: &str) -> Option<Val> {
    env.lock().unwrap().get(name).cloned()
}

struct Interpreter<'a> {
    ctx: &'a ToolContext,
    logs: Mutex<Vec<Value>>,
    phases: Mutex<Vec<String>>,
    inspects: Mutex<Vec<Value>>,
}

enum Flow {
    Normal,
    Return(Option<Val>),
}

impl<'a> Interpreter<'a> {
    async fn run(&self, stmts: &[Stmt], env: EnvRef, args: Value) -> Result<Val> {
        let mut global = env_get(&env, "__global__");
        let _ = &mut global;
        env.lock().unwrap().insert("args".into(), Val::Json(args));
        if let Flow::Return(v) = self.exec_stmts(stmts, env).await? {
            Ok(v.unwrap_or(Val::Json(Value::Null)))
        } else {
            Ok(Val::Json(Value::Null))
        }
    }

    fn exec_stmts<'b>(&'b self, stmts: &'b [Stmt], env: EnvRef) -> BoxFut<'b, Result<Flow>> {
        Box::pin(async move {
            for stmt in stmts {
                match self.exec_stmt(stmt, env.clone()).await? {
                    Flow::Normal => {}
                    ret => return Ok(ret),
                }
            }
            Ok(Flow::Normal)
        })
    }

    fn exec_stmt<'b>(&'b self, stmt: &'b Stmt, env: EnvRef) -> BoxFut<'b, Result<Flow>> {
        Box::pin(async move {
            match stmt {
                Stmt::Var(name, expr) => {
                    let val = self.eval_expr(expr, env.clone()).await?;
                    env.lock().unwrap().insert(name.clone(), val);
                    Ok(Flow::Normal)
                }
                Stmt::Return(expr) => {
                    let val = match expr {
                        Some(e) => Some(self.eval_expr(e, env).await?),
                        None => None,
                    };
                    Ok(Flow::Return(val))
                }
                Stmt::Expr(expr) => {
                    self.eval_expr(expr, env).await?;
                    Ok(Flow::Normal)
                }
                Stmt::Block(stmts) => self.exec_stmts(stmts, env).await,
                Stmt::If(cond, then, otherwise) => {
                    let c = self.eval_expr(cond, env.clone()).await?;
                    if c.truthy() {
                        self.exec_stmt(then, env).await
                    } else if let Some(o) = otherwise {
                        self.exec_stmt(o, env).await
                    } else {
                        Ok(Flow::Normal)
                    }
                }
                Stmt::ForOf(var, iter, body) => {
                    let it = self.eval_expr(iter, env.clone()).await?;
                    let items = match it.json() {
                        Value::Array(a) => a,
                        Value::String(s) => s.chars().map(|c| Value::String(c.to_string())).collect(),
                        _ => Vec::new(),
                    };
                    for item in items {
                        env.lock().unwrap().insert(var.clone(), Val::Json(item));
                        match self.exec_stmts(body, env.clone()).await? {
                            Flow::Normal => {}
                            ret => return Ok(ret),
                        }
                    }
                    Ok(Flow::Normal)
                }
            }
        })
    }

    fn eval_expr<'b>(&'b self, expr: &'b Expr, env: EnvRef) -> BoxFut<'b, Result<Val>> {
        Box::pin(async move {
            match expr {
                Expr::Null => Ok(Val::Json(Value::Null)),
                Expr::Bool(b) => Ok(Val::Json(Value::Bool(*b))),
                Expr::Num(n) => Ok(Val::Json(num_val(*n))),
                Expr::Str(s) => Ok(Val::Json(Value::String(s.clone()))),
                Expr::Template(raw) => {
                    let rendered = self.render_template(raw, env).await?;
                    Ok(Val::Json(Value::String(rendered)))
                }
                Expr::Ident(name) => env_get(&env, name).ok_or_else(|| {
                    HarnessError::new("WORKFLOW_ERROR", format!("undefined variable \"{name}\""))
                }),
                Expr::Array(items) => {
                    let mut out = Vec::new();
                    for it in items {
                        out.push(self.eval_expr(it, env.clone()).await?.json());
                    }
                    Ok(Val::Json(Value::Array(out)))
                }
                Expr::Object(entries) => {
                    let mut map = serde_json::Map::new();
                    for (k, v) in entries {
                        map.insert(k.clone(), self.eval_expr(v, env.clone()).await?.json());
                    }
                    Ok(Val::Json(Value::Object(map)))
                }
                Expr::Arrow(params, body) => Ok(Val::Func(Arc::new(FuncVal {
                    params: params.clone(),
                    body: body.clone(),
                    env: env.clone(),
                }))),
                Expr::Unary(op, inner) => {
                    let v = self.eval_expr(inner, env).await?;
                    match op.as_str() {
                        "await" => Ok(v),
                        "!" => Ok(Val::Json(Value::Bool(!v.truthy()))),
                        "-" => Ok(Val::Json(num_val(-v.json().as_f64().unwrap_or(0.0)))),
                        "+" => Ok(Val::Json(num_val(v.json().as_f64().unwrap_or(0.0)))),
                        "typeof" => {
                            let t = match v.json() {
                                Value::Null => "object",
                                Value::Bool(_) => "boolean",
                                Value::Number(_) => "number",
                                Value::String(_) => "string",
                                _ => "object",
                            };
                            Ok(Val::Json(Value::String(t.into())))
                        }
                        _ => Err(HarnessError::new("WORKFLOW_ERROR", format!("unknown unary {op}"))),
                    }
                }
                Expr::Binary(op, a, b) => {
                    let lv = self.eval_expr(a, env.clone()).await?;
                    if op == "&&" {
                        return if lv.truthy() { self.eval_expr(b, env).await } else { Ok(lv) };
                    }
                    if op == "||" || op == "??" {
                        if lv.truthy() && !matches!(lv.json(), Value::Null) {
                            return Ok(lv);
                        }
                        return self.eval_expr(b, env).await;
                    }
                    let rv = self.eval_expr(b, env).await?;
                    eval_binary(op, lv.json(), rv.json())
                }
                Expr::Ternary(c, a, b) => {
                    let cv = self.eval_expr(c, env.clone()).await?;
                    if cv.truthy() {
                        self.eval_expr(a, env).await
                    } else {
                        self.eval_expr(b, env).await
                    }
                }
                Expr::Member(obj, name) => {
                    let ov = self.eval_expr(obj, env).await?;
                    Ok(member_get(&ov.json(), name))
                }
                Expr::Index(obj, idx) => {
                    let ov = self.eval_expr(obj, env.clone()).await?;
                    let iv = self.eval_expr(idx, env).await?;
                    match (ov.json(), iv.json()) {
                        (Value::Array(a), Value::Number(n)) => {
                            let i = n.as_i64().unwrap_or(-1);
                            if i >= 0 {
                                Ok(Val::Json(a.get(i as usize).cloned().unwrap_or(Value::Null)))
                            } else {
                                Ok(Val::Json(Value::Null))
                            }
                        }
                        (Value::Object(m), Value::String(k)) => {
                            Ok(Val::Json(m.get(&k).cloned().unwrap_or(Value::Null)))
                        }
                        _ => Ok(Val::Json(Value::Null)),
                    }
                }
                Expr::Assign(name, op, value) => {
                    let v = self.eval_expr(value, env.clone()).await?;
                    let new_val = if op == "=" {
                        v
                    } else {
                        let old = env_get(&env, name).map(|x| x.json()).unwrap_or(Value::Null);
                        let delta = v.json();
                        match op.as_str() {
                            "+=" => apply_plus(old, delta),
                            "-=" => Val::Json(num_val(
                                old.as_f64().unwrap_or(0.0) - delta.as_f64().unwrap_or(0.0),
                            )),
                            _ => v,
                        }
                    };
                    env.lock().unwrap().insert(name.clone(), new_val.clone());
                    Ok(new_val)
                }
                Expr::Call(callee, arg_exprs) => {
                    // `tools.<name>(argsObject)` invokes another registered tool.
                    if let Expr::Member(obj, tool_name) = callee.as_ref() {
                        if let Expr::Ident(obj_name) = obj.as_ref() {
                            if obj_name == "tools" {
                                let args_value = if arg_exprs.is_empty() {
                                    json!({})
                                } else if arg_exprs.len() == 1 {
                                    self.eval_expr(&arg_exprs[0], env.clone()).await?.json()
                                } else {
                                    return Err(HarnessError::new(
                                        "WORKFLOW_ERROR",
                                        format!("tools.{tool_name} expects one arguments object"),
                                    ));
                                };
                                if !args_value.is_object() && !args_value.is_null() {
                                    return Err(HarnessError::new(
                                        "WORKFLOW_ERROR",
                                        format!("tools.{tool_name} arguments must be an object"),
                                    ));
                                }
                                let invoker = self.ctx.invoker.as_ref().ok_or_else(|| {
                                    HarnessError::new(
                                        "TOOL_CONTEXT_UNAVAILABLE",
                                        "tool invoker is not mounted for run_code",
                                    )
                                })?;
                                let call_id = format!("ptc-{}", dsh_core::random_id("call"));
                                let out = invoker
                                    .invoke(
                                        tool_name,
                                        if args_value.is_null() { json!({}) } else { args_value },
                                        self.ctx,
                                        &call_id,
                                    )
                                    .await?;
                                if out.is_error == Some(true) {
                                    return Err(HarnessError::new(
                                        out.error
                                            .as_ref()
                                            .and_then(|e| e.get("code"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("TOOL_ERROR"),
                                        out.content,
                                    ));
                                }
                                let val = serde_json::from_str::<Value>(out.content.trim())
                                    .unwrap_or(Value::String(out.content));
                                return Ok(Val::Json(val));
                            }
                        }
                    }
                    // `parallel([() => ..., ...])` needs the original callables,
                    // which cannot be recovered after JSON conversion.
                    if let Expr::Ident(name) = callee.as_ref() {
                        if name == "parallel" {
                            if arg_exprs.len() != 1 {
                                return Err(HarnessError::new(
                                    "WORKFLOW_ERROR",
                                    "parallel(thunks) requires exactly one array argument",
                                ));
                            }
                            let Expr::Array(elems) = &arg_exprs[0] else {
                                return Err(HarnessError::new(
                                    "WORKFLOW_ERROR",
                                    "parallel(thunks) requires an array of zero-argument functions",
                                ));
                            };
                            let mut funcs = Vec::new();
                            for e in elems {
                                funcs.push(self.eval_expr(e, env.clone()).await?);
                            }
                            let futs = funcs.into_iter().map(|f| {
                                async move { match self.call_value(f, Vec::new()).await {
                                    Ok(v) => v.json(),
                                    Err(_) => Value::Null,
                                } }
                            });
                            let results = futures::future::join_all(futs).await;
                            return Ok(Val::Json(Value::Array(results)));
                        }
                    }
                    if let Expr::Member(obj, method) = callee.as_ref() {
                        if let Expr::Ident(obj_name) = obj.as_ref() {
                            if obj_name == "Number" || obj_name == "Array" {
                                let mut vals = Vec::new();
                                for a in arg_exprs {
                                    vals.push(self.eval_expr(a, env.clone()).await?.json());
                                }
                                let out = match (obj_name.as_str(), method.as_str()) {
                                    ("Number", "isInteger") => vals
                                        .first()
                                        .and_then(Value::as_f64)
                                        .map(|f| f.fract() == 0.0)
                                        .unwrap_or(false),
                                    ("Array", "isArray") => vals.first().map(Value::is_array).unwrap_or(false),
                                    _ => {
                                        return Err(HarnessError::new(
                                            "WORKFLOW_ERROR",
                                            format!("unsupported {obj_name}.{method}"),
                                        ));
                                    }
                                };
                                return Ok(Val::Json(Value::Bool(out)));
                            }
                        }
                    }
                    // Method calls on arrays/strings/JSON are handled before evaluating
                    // the callee into a value.
                    if let Expr::Member(obj, method) = callee.as_ref() {
                        if let Expr::Ident(obj_name) = obj.as_ref() {
                            if obj_name == "JSON" {
                                let mut vals = Vec::new();
                                for a in arg_exprs {
                                    vals.push(self.eval_expr(a, env.clone()).await?.json());
                                }
                                return match method.as_str() {
                                    "stringify" => Ok(Val::Json(Value::String(
                                        serde_json::to_string_pretty(&vals.first().cloned().unwrap_or(Value::Null))
                                            .unwrap_or_default(),
                                    ))),
                                    "parse" => {
                                        let s = vals.first().and_then(Value::as_str).unwrap_or("null");
                                        serde_json::from_str::<Value>(s)
                                            .map(Val::Json)
                                            .map_err(|e| HarnessError::new("WORKFLOW_ERROR", e.to_string()))
                                    }
                                    _ => Err(HarnessError::new(
                                        "WORKFLOW_ERROR",
                                        format!("unsupported JSON.{method}"),
                                    )),
                                };
                            }
                        }
                        let target = self.eval_expr(obj, env.clone()).await?;
                        let mut args = Vec::new();
                        for a in arg_exprs {
                            args.push(self.eval_expr(a, env.clone()).await?);
                        }
                        return self.call_method(target, method, args).await;
                    }
                    let func = self.eval_expr(callee, env.clone()).await?;
                    let mut args = Vec::new();
                    for a in arg_exprs {
                        args.push(self.eval_expr(a, env.clone()).await?);
                    }
                    self.call_value(func, args).await
                }
            }
        })
    }

    fn render_template<'b>(&'b self, raw: &'b str, env: EnvRef) -> BoxFut<'b, Result<String>> {
        Box::pin(async move {
            let chars: Vec<char> = raw.chars().collect();
            let mut out = String::new();
            let mut i = 0;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    out.push(match chars[i] {
                        'n' => '\n',
                        't' => '\t',
                        '`' => '`',
                        '$' => '$',
                        other => other,
                    });
                    i += 1;
                    continue;
                }
                if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    i += 2;
                    let start = i;
                    let mut depth = 1;
                    while i < chars.len() && depth > 0 {
                        match chars[i] {
                            '{' => depth += 1,
                            '}' => depth -= 1,
                            '\'' | '"' | '`' => {
                                let q = chars[i];
                                i += 1;
                                while i < chars.len() && chars[i] != q {
                                    if chars[i] == '\\' {
                                        i += 1;
                                    }
                                    i += 1;
                                }
                            }
                            _ => {}
                        }
                        if depth == 0 {
                            break;
                        }
                        i += 1;
                    }
                    let expr_src: String = chars[start..i.min(chars.len())].iter().collect();
                    i += 1;
                    let mut parser = Parser::new(&expr_src)?;
                    let expr = parser.parse_expr()?;
                    let val = self.eval_expr(&expr, env.clone()).await?.json();
                    out.push_str(&match val {
                        Value::String(s) => s,
                        Value::Null => String::new(),
                        other => other.to_string(),
                    });
                    continue;
                }
                out.push(chars[i]);
                i += 1;
            }
            Ok(out)
        })
    }

    fn call_value<'b>(&'b self, func: Val, args: Vec<Val>) -> BoxFut<'b, Result<Val>> {
        Box::pin(async move {
            let Val::Func(f) = func else {
                return Err(HarnessError::new("WORKFLOW_ERROR", "value is not callable"));
            };
            // Builtin functions are installed as global identifiers handled here
            // through their parameter marker `__native`.
            if f.params.first().map(|p| p == "__native").unwrap_or(false) {
                return self.call_native(&f.body, args).await;
            }
            let call_env = new_env(None);
            {
                let mut map = call_env.lock().unwrap();
                // Snapshot closure bindings so functions can read globals.
                for (k, v) in f.env.lock().unwrap().iter() {
                    map.insert(k.clone(), v.clone());
                }
                map.insert("__global__".into(), Val::Json(Value::Null));
                for (i, p) in f.params.iter().enumerate() {
                    map.insert(p.clone(), args.get(i).cloned().unwrap_or(Val::Json(Value::Null)));
                }
            }
            match self.exec_stmts(&f.body, call_env).await? {
                Flow::Return(v) => Ok(v.unwrap_or(Val::Json(Value::Null))),
                Flow::Normal => Ok(Val::Json(Value::Null)),
            }
        })
    }

    fn call_method<'b>(&'b self, target: Val, method: &'b str, args: Vec<Val>) -> BoxFut<'b, Result<Val>> {
        Box::pin(async move {
            let value = target.json();
            let first_fn = args.first().cloned();
            match (value, method) {
                (Value::Array(items), "map") | (Value::Array(items), "filter")
                | (Value::Array(items), "find") => {
                    let func = first_fn.ok_or_else(|| HarnessError::new("WORKFLOW_ERROR", "missing callback"))?;
                    let mut out = Vec::new();
                    for (idx, item) in items.iter().enumerate() {
                        let res = self
                            .call_value(
                                func.clone(),
                                vec![Val::Json(item.clone()), Val::Json(json!(idx))],
                            )
                            .await?
                            .json();
                        match method {
                            "map" => out.push(res),
                            "filter" => {
                                if Val::Json(res).truthy() {
                                    out.push(item.clone());
                                }
                            }
                            "find" => {
                                if Val::Json(res).truthy() {
                                    return Ok(Val::Json(item.clone()));
                                }
                            }
                            _ => {}
                        }
                    }
                    if method == "find" {
                        Ok(Val::Json(Value::Null))
                    } else {
                        Ok(Val::Json(Value::Array(out)))
                    }
                }
                (Value::Array(items), "forEach") => {
                    let func = first_fn.ok_or_else(|| HarnessError::new("WORKFLOW_ERROR", "missing callback"))?;
                    for (idx, item) in items.iter().enumerate() {
                        self.call_value(func.clone(), vec![Val::Json(item.clone()), Val::Json(json!(idx))])
                            .await?;
                    }
                    Ok(Val::Json(Value::Null))
                }
                (Value::Array(items), "join") => {
                    let sep = args
                        .first()
                        .map(|v| v.json().as_str().unwrap_or("").to_string())
                        .unwrap_or_else(|| ",".into());
                    let parts: Vec<String> = items
                        .iter()
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        })
                        .collect();
                    Ok(Val::Json(Value::String(parts.join(&sep))))
                }
                (Value::Array(items), "includes") => {
                    let needle = args.first().map(|v| v.json()).unwrap_or(Value::Null);
                    Ok(Val::Json(Value::Bool(items.iter().any(|i| i == &needle))))
                }
                (Value::Array(items), "slice") => {
                    let start = args.first().and_then(|v| v.json().as_i64()).unwrap_or(0).max(0) as usize;
                    let end = args
                        .get(1)
                        .and_then(|v| v.json().as_i64())
                        .map(|n| n.max(0) as usize)
                        .unwrap_or(items.len())
                        .min(items.len());
                    let start = start.min(items.len());
                    Ok(Val::Json(Value::Array(items[start..end.max(start)].to_vec())))
                }
                (Value::String(s), "split") => {
                    let sep = args
                        .first()
                        .and_then(|v| v.json().as_str().map(str::to_string))
                        .unwrap_or_else(|| ",".into());
                    Ok(Val::Json(Value::Array(
                        s.split(&sep).map(|p| Value::String(p.to_string())).collect(),
                    )))
                }
                (Value::String(s), "trim") => Ok(Val::Json(Value::String(s.trim().to_string()))),
                (Value::String(s), "toLowerCase") => Ok(Val::Json(Value::String(s.to_lowercase()))),
                (Value::String(s), "toUpperCase") => Ok(Val::Json(Value::String(s.to_uppercase()))),
                (Value::String(s), "includes") => {
                    let needle = args.first().and_then(|v| v.json().as_str().map(str::to_string)).unwrap_or_default();
                    Ok(Val::Json(Value::Bool(s.contains(&needle))))
                }
                (other, method) => Err(HarnessError::new(
                    "WORKFLOW_ERROR",
                    format!("unsupported method {method} on {}", if other.is_array() { "array" } else { "value" }),
                )),
            }
        })
    }

    fn call_native<'b>(&'b self, body: &'b [Stmt], args: Vec<Val>) -> BoxFut<'b, Result<Val>> {
        Box::pin(async move {
            // Native name is stored in the first statement as `return "name"`.
            let mut name = String::new();
            if let Some(Stmt::Return(Some(Expr::Str(s)))) = body.first() {
                name = s.clone();
            }
            match name.as_str() {
                "Boolean" => Ok(args.first().cloned().unwrap_or(Val::Json(Value::Bool(false)))),
                "String" => {
                    let v = args.first().map(|a| a.json()).unwrap_or(Value::Null);
                    let s = match v {
                        Value::String(s) => s,
                        Value::Null => "null".into(),
                        other => other.to_string(),
                    };
                    Ok(Val::Json(Value::String(s)))
                }
                "Number" => {
                    let n = match args.first().map(|a| a.json()).unwrap_or(Value::Null) {
                        Value::Number(n) => n.as_f64().unwrap_or(0.0),
                        Value::String(s) => s.parse::<f64>().unwrap_or(0.0),
                        Value::Bool(b) => if b { 1.0 } else { 0.0 },
                        _ => 0.0,
                    };
                    Ok(Val::Json(json!(n)))
                }
                "Number.isInteger" => {
                    let ok = args
                        .first()
                        .and_then(|a| a.json().as_f64())
                        .map(|f| f.fract() == 0.0)
                        .unwrap_or(false);
                    Ok(Val::Json(Value::Bool(ok)))
                }
                "Array.isArray" => {
                    Ok(Val::Json(Value::Bool(args.first().map(|a| a.json().is_array()).unwrap_or(false))))
                }
                "log" => {
                    for a in &args {
                        self.logs.lock().unwrap().push(a.json());
                    }
                    Ok(Val::Json(Value::Null))
                }
                "inspect" => {
                    for a in &args {
                        self.inspects.lock().unwrap().push(a.json());
                    }
                    Ok(Val::Json(Value::Null))
                }
                "phase" => {
                    let title = args
                        .first()
                        .and_then(|a| a.json().as_str().map(str::to_string))
                        .ok_or_else(|| HarnessError::new("WORKFLOW_ERROR", "phase(title) requires a string title"))?;
                    self.phases.lock().unwrap().push(title);
                    Ok(Val::Json(Value::Null))
                }
                "agent" => {
                    let prompt = args
                        .first()
                        .and_then(|a| a.json().as_str().map(str::to_string))
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| HarnessError::new("WORKFLOW_ERROR", "agent() requires a non-empty prompt string"))?;
                    let opts = args.get(1).map(|a| a.json()).unwrap_or(Value::Null);
                    let label = opts.get("label").and_then(Value::as_str).unwrap_or("workflow agent");
                    let model = opts.get("model").and_then(Value::as_str);
                    let phase = opts.get("phase").and_then(Value::as_str);
                    let schema = opts.get("schema");
                    if let Some(s) = schema {
                        validate_supported_schema(s)?;
                    }
                    let control = self.ctx.subagents.as_ref().ok_or_else(|| {
                        HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "subagent runtime is not mounted")
                    })?;
                    match control.spawn_sync(self.ctx, label, &prompt, model, phase).await {
                        Ok(text) => {
                            if let Some(s) = schema {
                                match serde_json::from_str::<Value>(text.trim()) {
                                    Ok(v) if validate_schema(&v, s) => Ok(Val::Json(v)),
                                    _ => Ok(Val::Json(Value::Null)),
                                }
                            } else {
                                Ok(Val::Json(Value::String(text)))
                            }
                        }
                        Err(_) => Ok(Val::Json(Value::Null)),
                    }
                }
                "pipeline" => {
                    let items = match args.first().map(|a| a.json()) {
                        Some(Value::Array(a)) => a,
                        _ => return Err(HarnessError::new("WORKFLOW_ERROR", "pipeline(items, ...stages) requires an array")),
                    };
                    let stages: Vec<Val> = args.iter().skip(1).cloned().collect();
                    if stages.is_empty() {
                        return Err(HarnessError::new("WORKFLOW_ERROR", "pipeline requires at least one stage"));
                    }
                    let mut results = Vec::new();
                    for (idx, item) in items.iter().enumerate() {
                        let mut prev = Val::Json(item.clone());
                        let mut failed = false;
                        for stage in &stages {
                            let call_args = vec![
                                prev.clone(),
                                Val::Json(item.clone()),
                                Val::Json(json!(idx)),
                            ];
                            match self.call_value(stage.clone(), call_args).await {
                                Ok(v) => prev = v,
                                Err(_) => {
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        results.push(if failed { Value::Null } else { prev.json() });
                    }
                    Ok(Val::Json(Value::Array(results)))
                }
                "parallel" => Err(HarnessError::new(
                    "WORKFLOW_ERROR",
                    "parallel(thunks) must be called directly with an array literal of functions",
                )),
                other => Err(HarnessError::new("WORKFLOW_ERROR", format!("unknown function \"{other}\""))),
            }
        })
    }
}

fn num_val(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        Value::Number((f as i64).into())
    } else {
        json!(f)
    }
}

fn apply_plus(a: Value, b: Value) -> Val {
    match (a, b) {
        (Value::String(x), Value::String(y)) => Val::Json(Value::String(format!("{x}{y}"))),
        (Value::String(x), y) => Val::Json(Value::String(format!("{x}{}", json_str(&y)))),
        (x, Value::String(y)) => Val::Json(Value::String(format!("{}{y}", json_str(&x)))),
        (Value::Array(mut x), Value::Array(y)) => {
            x.extend(y);
            Val::Json(Value::Array(x))
        }
        (x, y) => Val::Json(num_val(
            x.as_f64().unwrap_or(0.0) + y.as_f64().unwrap_or(0.0),
        )),
    }
}

fn json_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

fn eval_binary(op: &str, a: Value, b: Value) -> Result<Val> {
    let out = match op {
        "+" => return Ok(apply_plus(a, b)),
        "-" => num_val(a.as_f64().unwrap_or(0.0) - b.as_f64().unwrap_or(0.0)),
        "*" => num_val(a.as_f64().unwrap_or(0.0) * b.as_f64().unwrap_or(0.0)),
        "/" => num_val(a.as_f64().unwrap_or(0.0) / b.as_f64().unwrap_or(1.0)),
        "%" => num_val(a.as_f64().unwrap_or(0.0) % b.as_f64().unwrap_or(1.0)),
        "==" | "===" => Value::Bool(a == b),
        "!=" | "!==" => Value::Bool(a != b),
        "<" => Value::Bool(a.as_f64().unwrap_or(0.0) < b.as_f64().unwrap_or(0.0)),
        ">" => Value::Bool(a.as_f64().unwrap_or(0.0) > b.as_f64().unwrap_or(0.0)),
        "<=" => Value::Bool(a.as_f64().unwrap_or(0.0) <= b.as_f64().unwrap_or(0.0)),
        ">=" => Value::Bool(a.as_f64().unwrap_or(0.0) >= b.as_f64().unwrap_or(0.0)),
        other => {
            return Err(HarnessError::new(
                "WORKFLOW_ERROR",
                format!("unsupported operator {other}"),
            ));
        }
    };
    Ok(Val::Json(out))
}

fn member_get(v: &Value, name: &str) -> Val {
    match (v, name) {
        (Value::Array(a), "length") => Val::Json(json!(a.len())),
        (Value::String(s), "length") => Val::Json(json!(s.chars().count())),
        (Value::Object(m), key) => Val::Json(m.get(key).cloned().unwrap_or(Value::Null)),
        _ => Val::Json(Value::Null),
    }
}

fn validate_supported_schema(schema: &Value) -> Result<()> {
    let obj = schema
        .as_object()
        .ok_or_else(|| HarnessError::new("WORKFLOW_ERROR", "opts.schema must be an object"))?;
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(HarnessError::new(
            "WORKFLOW_ERROR",
            "opts.schema must be an object-rooted JSON Schema",
        ));
    }
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "type" | "properties" | "required" | "additionalProperties" | "items" | "enum" | "const" | "oneOf"
        ) {
            return Err(HarnessError::new(
                "WORKFLOW_ERROR",
                format!("unsupported schema keyword \"{key}\""),
            ));
        }
    }
    Ok(())
}

fn validate_schema(value: &Value, schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else { return false };
    if let Some(c) = obj.get("const") {
        return value == c;
    }
    if let Some(e) = obj.get("enum").and_then(Value::as_array) {
        return e.iter().any(|x| x == value);
    }
    if let Some(one) = obj.get("oneOf").and_then(Value::as_array) {
        let count = one.iter().filter(|s| validate_schema(value, s)).count();
        return count == 1;
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("object") => {
            let Some(map) = value.as_object() else { return false };
            if let Some(required) = obj.get("required").and_then(Value::as_array) {
                for r in required {
                    if let Some(k) = r.as_str() {
                        if !map.contains_key(k) {
                            return false;
                        }
                    }
                }
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                for (k, v) in map {
                    if let Some(schema) = props.get(k) {
                        if !validate_schema(v, schema) {
                            return false;
                        }
                    } else if obj.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
                        return false;
                    }
                }
            }
            true
        }
        Some("array") => {
            let Some(arr) = value.as_array() else { return false };
            match obj.get("items") {
                Some(s) => arr.iter().all(|v| validate_schema(v, s)),
                None => true,
            }
        }
        Some("string") => value.is_string(),
        Some("number") => value.is_number(),
        Some("integer") => value.as_i64().is_some(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        _ => true,
    }
}

/// Install native helper bindings into an environment.
fn install_natives(env: &EnvRef) {
    for name in [
        "Boolean",
        "String",
        "Number",
        "Array",
        "JSON",
        "log",
        "inspect",
        "phase",
        "agent",
        "pipeline",
        "parallel",
    ] {
        env.lock().unwrap().insert(
            name.to_string(),
            Val::Func(Arc::new(FuncVal {
                params: vec!["__native".into()],
                body: vec![Stmt::Return(Some(Expr::Str(name.to_string())))],
                env: env.clone(),
            })),
        );
    }
    // Number.isInteger / Array.isArray / JSON methods are handled in call
    // paths; keep placeholder native names callable.
    for dotted in ["Number.isInteger", "Array.isArray", "JSON.stringify", "JSON.parse"] {
        env.lock().unwrap().insert(
            dotted.to_string(),
            Val::Func(Arc::new(FuncVal {
                params: vec!["__native".into()],
                body: vec![Stmt::Return(Some(Expr::Str(dotted.to_string())))],
                env: env.clone(),
            })),
        );
    }
}

pub struct WorkflowTool;

#[async_trait]
impl Tool for WorkflowTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "workflow".into(),
            description: "Run a workflow script that orchestrates subagents at scale. Hooks: agent(prompt, opts?), pipeline(items, ...stages), parallel(thunks), phase(title), log(message), args. End with `return <value>`; the JSON-serializable value is this tool's result.".into(),
            parameters: object_schema(
                json!({
                    "script": {"type": "string", "description": "The plain script body. Top-level await is allowed. End with `return <value>`."},
                    "meta": {
                        "type": "object",
                        "description": "The workflow identity as plain JSON.",
                        "additionalProperties": true,
                        "properties": {
                            "name": {"type": "string"},
                            "description": {"type": "string"},
                            "whenToUse": {"type": "string"},
                            "phases": {"type": "array", "items": {"type": "object"}}
                        },
                        "required": ["name", "description"]
                    },
                    "args": {"type": "object", "description": "Optional JSON input exposed to the script as the `args` global.", "additionalProperties": true},
                    "run_in_background": {"type": "boolean", "description": "Run as a background job."}
                }),
                &["script", "meta"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let script = args.get("script").and_then(Value::as_str).unwrap_or("");
        if script.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: script must be a non-empty string"));
        }
        let meta = args.get("meta").cloned().unwrap_or(Value::Null);
        let meta_name = meta.get("name").and_then(Value::as_str).unwrap_or("");
        let meta_desc = meta.get("description").and_then(Value::as_str).unwrap_or("");
        if meta_name.is_empty() || meta_desc.is_empty() {
            return Err(HarnessError::invalid_args(
                "invalid arguments: meta.name and meta.description are required",
            ));
        }
        if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            return Err(HarnessError::new(
                "WORKFLOW_BACKGROUND_UNSUPPORTED",
                "run_in_background is not supported by the Rust workflow engine",
            ));
        }
        let input_args = args.get("args").cloned().unwrap_or_else(|| json!({}));
        let mut parser = Parser::new(script)?;
        let stmts = parser.parse_program()?;
        let env = new_env(None);
        install_natives(&env);
        let interp = Interpreter {
            ctx,
            logs: Mutex::new(Vec::new()),
            phases: Mutex::new(Vec::new()),
            inspects: Mutex::new(Vec::new()),
        };
        let result = interp.run(&stmts, env, input_args).await?;
        let result_json = result.json();
        let logs = interp.logs.lock().unwrap().clone();
        let phases = interp.phases.lock().unwrap().clone();
        let text = serde_json::to_string_pretty(&result_json).unwrap_or_else(|_| result_json.to_string());
        Ok(ToolOutput::ok(text).with_meta(json!({
            "result": result_json,
            "logs": logs,
            "phases": phases,
            "meta": meta,
        })))
    }
}



fn strip_typescript(src: &str) -> String {
    let mut out = String::new();
    let import_re = regex::Regex::new(r"^\s*(?:import|export)\b.*$").unwrap();
    let type_re = regex::Regex::new(r"^\s*type\s+[A-Za-z_$][\w$]*\s*=.*$").unwrap();
    let interface_re = regex::Regex::new(r"(?s)\binterface\s+[A-Za-z_$][\w$]*\s*\{[^}]*\}").unwrap();
    let decl_re = regex::Regex::new(r"(?m)^(\s*(?:const|let|var)\s+[A-Za-z_$][\w$]*)\s*:\s*[^=\n]+=").unwrap();
    let arrow_re = regex::Regex::new(r"\)\s*:\s*[^=;{\n]+=>").unwrap();
    let func_ret_re = regex::Regex::new(r"\)\s*:\s*[^=;{\n]+\{").unwrap();
    let cast_re = regex::Regex::new(r"\s+as\s+[A-Za-z_$][\w$<>\[\]|&, ]*").unwrap();
    let interface_stripped = interface_re.replace_all(src, "");
    for line in interface_stripped.lines() {
        if import_re.is_match(line) || type_re.is_match(line) {
            continue;
        }
        let l = decl_re.replace(line, "$1 =");
        let l = arrow_re.replace(&l, ") =>");
        let l = func_ret_re.replace(&l, ") {");
        let l = cast_re.replace_all(&l, "");
        out.push_str(&l);
        out.push('\n');
    }
    // Strip type annotations inside function parameter lists.
    let func_param_re = regex::Regex::new(r"(function\s+[A-Za-z_$][\w$]*\s*\()([^)]*)(\))").unwrap();
    let param_type_re = regex::Regex::new(r"([A-Za-z_$][\w$]*)\s*\??\s*:\s*[A-Za-z_$][\w$<>\[\]|&, ]*").unwrap();
    func_param_re
        .replace_all(&out, |caps: &regex::Captures| {
            let params = param_type_re.replace_all(&caps[2], "$1");
            format!("{}{}{}", &caps[1], params, &caps[3])
        })
        .to_string()
}

/// Execute a `run_code` program against the registered tool invoker.
pub(crate) async fn execute_code_block(
    ctx: &ToolContext,
    code: &str,
    args: Value,
) -> Result<(Value, Vec<Value>, Vec<Value>)> {
    let stripped = strip_typescript(code);
    let mut parser = Parser::new(&stripped)?;
    let stmts = parser.parse_program()?;
    let env = new_env(None);
    install_natives(&env);
    let interp = Interpreter {
        ctx,
        logs: Mutex::new(Vec::new()),
        phases: Mutex::new(Vec::new()),
        inspects: Mutex::new(Vec::new()),
    };
    let result = interp.run(&stmts, env, args).await?.json();
    let inspects = interp.inspects.lock().unwrap().clone();
    let logs = interp.logs.lock().unwrap().clone();
    Ok((result, inspects, logs))
}

pub struct RunCodeTool;

#[async_trait]
impl Tool for RunCodeTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "run_code".into(),
            description: "Execute a program against the available tools. Takes two required arguments: `code`, the program to execute, and `description`, a short summary of what the program does. Call tools as `await tools.name(args)`. Show selected values with inspect(...values). Top-level await and declarations are supported.".into(),
            parameters: object_schema(
                json!({
                    "code": {"type": "string", "description": "The program body. Call tools as await tools.<name>(args); show values with inspect(...)."},
                    "description": {"type": "string", "description": "A short summary of what the program does."}
                }),
                &["code", "description"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let code = args.get("code").and_then(Value::as_str).unwrap_or("");
        let description = args.get("description").and_then(Value::as_str).unwrap_or("");
        if code.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: code must be a non-empty string"));
        }
        if description.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: description must be a non-empty string"));
        }
        let (result, inspects, logs) = execute_code_block(ctx, code, json!({})).await?;
        let mut parts: Vec<String> = Vec::new();
        for v in &inspects {
            match v {
                Value::String(s) => parts.push(s.clone()),
                other => parts.push(serde_json::to_string_pretty(other).unwrap_or_default()),
            }
        }
        if parts.is_empty() && !result.is_null() {
            parts.push(serde_json::to_string_pretty(&result).unwrap_or_default());
        }
        if parts.is_empty() {
            parts.push("(no output)".into());
        }
        let text = parts.join("\n");
        Ok(ToolOutput::ok(text).with_meta(json!({
            "description": description,
            "output": inspects,
            "result": result,
            "logs": logs,
        })))
    }
}
