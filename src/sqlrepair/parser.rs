//! Minimal SQLite SELECT parser matching `github.com/rqlite/sql`'s AST semantics
//! needed by `sqlrepair` (single-SELECT validation, compound result columns,
//! expression canonicalization, JOIN detection, and JSON `->`/`->>` spans).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Ident(String),
    QuotedIdent(String, char), // raw unescaped content + quote char ('"' / '`' / '[')
    StringLit(String),         // unescaped string content
    NumberLit(String),
    BlobLit(String),
    Bind(String),
    LParen,
    RParen,
    Comma,
    Dot,
    Semi,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Concat, // ||
    Arrow,  // ->
    Arrow2, // ->>
    Eq,     // = or ==
    Neq,    // != or <>
    Lt,     // <
    Le,     // <=
    Gt,     // >
    Ge,     // >=
    BitAnd, // &
    BitOr,  // |
    BitNot, // ~
    LShift, // <<
    RShift, // >>
    Eof,
}

#[derive(Debug, Clone)]
pub struct LexToken {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

pub fn tokenize(src: &str) -> Option<Vec<LexToken>> {
    let b = src.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let ch = b[i];
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Handle non-ASCII whitespace if any
        if ch >= 0x80 {
            let c = src[i..].chars().next()?;
            if c.is_whitespace() {
                i += c.len_utf8();
                continue;
            }
        }
        let start = i;
        match ch {
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                i += 2;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                let mut closed = false;
                while i + 1 < b.len() {
                    if b[i] == b'*' && b[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return None;
                }
                continue;
            }
            b'\'' => {
                i += 1;
                let mut val = String::new();
                let mut closed = false;
                while i < b.len() {
                    if b[i] == b'\'' {
                        if i + 1 < b.len() && b[i + 1] == b'\'' {
                            val.push('\'');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    let c = src[i..].chars().next()?;
                    val.push(c);
                    i += c.len_utf8();
                }
                if !closed {
                    return None;
                }
                out.push(LexToken {
                    kind: TokenKind::StringLit(val),
                    start,
                    end: i,
                });
            }
            b'"' | b'`' => {
                let q = ch;
                i += 1;
                let mut val = String::new();
                let mut closed = false;
                while i < b.len() {
                    if b[i] == q {
                        if i + 1 < b.len() && b[i + 1] == q {
                            val.push(q as char);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    let c = src[i..].chars().next()?;
                    val.push(c);
                    i += c.len_utf8();
                }
                if !closed {
                    return None;
                }
                out.push(LexToken {
                    kind: TokenKind::QuotedIdent(val, q as char),
                    start,
                    end: i,
                });
            }
            b'[' => {
                i += 1;
                let mut val = String::new();
                let mut closed = false;
                while i < b.len() {
                    if b[i] == b']' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    let c = src[i..].chars().next()?;
                    val.push(c);
                    i += c.len_utf8();
                }
                if !closed {
                    return None;
                }
                out.push(LexToken {
                    kind: TokenKind::QuotedIdent(val, '['),
                    start,
                    end: i,
                });
            }
            b'(' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::LParen,
                    start,
                    end: i,
                });
            }
            b')' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::RParen,
                    start,
                    end: i,
                });
            }
            b',' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::Comma,
                    start,
                    end: i,
                });
            }
            b';' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::Semi,
                    start,
                    end: i,
                });
            }
            b'*' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::Star,
                    start,
                    end: i,
                });
            }
            b'+' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::Plus,
                    start,
                    end: i,
                });
            }
            b'/' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::Slash,
                    start,
                    end: i,
                });
            }
            b'%' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::Percent,
                    start,
                    end: i,
                });
            }
            b'&' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::BitAnd,
                    start,
                    end: i,
                });
            }
            b'~' => {
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::BitNot,
                    start,
                    end: i,
                });
            }
            b'-' => {
                if i + 2 < b.len() && b[i + 1] == b'>' && b[i + 2] == b'>' {
                    i += 3;
                    out.push(LexToken {
                        kind: TokenKind::Arrow2,
                        start,
                        end: i,
                    });
                } else if i + 1 < b.len() && b[i + 1] == b'>' {
                    i += 2;
                    out.push(LexToken {
                        kind: TokenKind::Arrow,
                        start,
                        end: i,
                    });
                } else {
                    i += 1;
                    out.push(LexToken {
                        kind: TokenKind::Minus,
                        start,
                        end: i,
                    });
                }
            }
            b'|' => {
                if i + 1 < b.len() && b[i + 1] == b'|' {
                    i += 2;
                    out.push(LexToken {
                        kind: TokenKind::Concat,
                        start,
                        end: i,
                    });
                } else {
                    i += 1;
                    out.push(LexToken {
                        kind: TokenKind::BitOr,
                        start,
                        end: i,
                    });
                }
            }
            b'=' => {
                if i + 1 < b.len() && b[i + 1] == b'=' {
                    i += 2;
                } else {
                    i += 1;
                }
                out.push(LexToken {
                    kind: TokenKind::Eq,
                    start,
                    end: i,
                });
            }
            b'!' if i + 1 < b.len() && b[i + 1] == b'=' => {
                i += 2;
                out.push(LexToken {
                    kind: TokenKind::Neq,
                    start,
                    end: i,
                });
            }
            b'<' => {
                if i + 1 < b.len() && b[i + 1] == b'=' {
                    i += 2;
                    out.push(LexToken {
                        kind: TokenKind::Le,
                        start,
                        end: i,
                    });
                } else if i + 1 < b.len() && b[i + 1] == b'>' {
                    i += 2;
                    out.push(LexToken {
                        kind: TokenKind::Neq,
                        start,
                        end: i,
                    });
                } else if i + 1 < b.len() && b[i + 1] == b'<' {
                    i += 2;
                    out.push(LexToken {
                        kind: TokenKind::LShift,
                        start,
                        end: i,
                    });
                } else {
                    i += 1;
                    out.push(LexToken {
                        kind: TokenKind::Lt,
                        start,
                        end: i,
                    });
                }
            }
            b'>' => {
                if i + 1 < b.len() && b[i + 1] == b'=' {
                    i += 2;
                    out.push(LexToken {
                        kind: TokenKind::Ge,
                        start,
                        end: i,
                    });
                } else if i + 1 < b.len() && b[i + 1] == b'>' {
                    i += 2;
                    out.push(LexToken {
                        kind: TokenKind::RShift,
                        start,
                        end: i,
                    });
                } else {
                    i += 1;
                    out.push(LexToken {
                        kind: TokenKind::Gt,
                        start,
                        end: i,
                    });
                }
            }
            b'.' => {
                if i + 1 < b.len() && b[i + 1].is_ascii_digit() {
                    i += 1;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                        i += 1;
                        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                            i += 1;
                        }
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    out.push(LexToken {
                        kind: TokenKind::NumberLit(src[start..i].to_string()),
                        start,
                        end: i,
                    });
                } else {
                    i += 1;
                    out.push(LexToken {
                        kind: TokenKind::Dot,
                        start,
                        end: i,
                    });
                }
            }
            b'0'..=b'9' => {
                if ch == b'0' && i + 1 < b.len() && (b[i + 1] == b'x' || b[i + 1] == b'X') {
                    i += 2;
                    while i < b.len() && b[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                } else {
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i < b.len() && b[i] == b'.' {
                        i += 1;
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                        i += 1;
                        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                            i += 1;
                        }
                        if i >= b.len() || !b[i].is_ascii_digit() {
                            return None;
                        }
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                }
                out.push(LexToken {
                    kind: TokenKind::NumberLit(src[start..i].to_string()),
                    start,
                    end: i,
                });
            }
            b'?' => {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                out.push(LexToken {
                    kind: TokenKind::Bind(src[start..i].to_string()),
                    start,
                    end: i,
                });
            }
            b':' | b'@' | b'$' => {
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(LexToken {
                    kind: TokenKind::Bind(src[start..i].to_string()),
                    start,
                    end: i,
                });
            }
            b'x' | b'X' if i + 1 < b.len() && b[i + 1] == b'\'' => {
                i += 2;
                let hex_start = i;
                while i < b.len() && b[i] != b'\'' {
                    i += 1;
                }
                if i >= b.len() {
                    return None;
                }
                let hex = src[hex_start..i].to_string();
                i += 1;
                out.push(LexToken {
                    kind: TokenKind::BlobLit(hex),
                    start,
                    end: i,
                });
            }
            _ => {
                let c = src[i..].chars().next()?;
                if c == '_' || c.is_alphabetic() {
                    i += c.len_utf8();
                    while i < b.len() {
                        let nc = src[i..].chars().next()?;
                        if nc == '_' || nc == '$' || nc.is_alphanumeric() {
                            i += nc.len_utf8();
                        } else {
                            break;
                        }
                    }
                    out.push(LexToken {
                        kind: TokenKind::Ident(src[start..i].to_string()),
                        start,
                        end: i,
                    });
                } else {
                    return None;
                }
            }
        }
    }
    out.push(LexToken {
        kind: TokenKind::Eof,
        start: b.len(),
        end: b.len(),
    });
    Some(out)
}

#[derive(Debug, Clone)]
pub struct Ident {
    pub name: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone)]
pub struct SelectStatement {
    pub with: Vec<Cte>,
    pub columns: Vec<ResultColumn>,
    pub source: Option<Source>,
    pub where_expr: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub compound: Option<Box<(CompoundOp, SelectStatement)>>,
    pub ordering_terms: Vec<OrderingTerm>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct Cte {
    pub name: String,
    pub select: Box<SelectStatement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompoundOp {
    Union,
    UnionAll,
    Intersect,
    Except,
}

#[derive(Debug, Clone)]
pub struct ResultColumn {
    pub star: bool,
    pub expr: Option<Expr>,
    pub alias: Option<Ident>,
}

#[derive(Debug, Clone)]
pub enum Source {
    Table {
        schema: Option<String>,
        name: String,
        alias: Option<String>,
        args: Vec<Expr>,
    },
    Subquery {
        select: Box<SelectStatement>,
        alias: Option<String>,
    },
    Paren(Box<Source>),
    Join {
        left: Box<Source>,
        right: Box<Source>,
        on: Option<Expr>,
        using: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct OrderingTerm {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Ident(Ident),
    QualifiedRef {
        schema: Option<Ident>,
        table: Ident,
        column: Option<Ident>, // None if `table.*`
        star: bool,
        start: usize,
        end: usize,
    },
    StringLit {
        value: String,
        start: usize,
        end: usize,
    },
    NumberLit {
        value: String,
        start: usize,
        end: usize,
    },
    BlobLit {
        value: String,
        start: usize,
        end: usize,
    },
    BoolLit {
        value: bool,
        start: usize,
        end: usize,
    },
    NullLit {
        start: usize,
        end: usize,
    },
    TimestampLit {
        value: String,
        start: usize,
        end: usize,
    },
    Bind {
        name: String,
        start: usize,
        end: usize,
    },
    Paren {
        inner: Box<Expr>,
        lparen: usize,
        rparen: usize,
    },
    ExprList {
        exprs: Vec<Expr>,
        lparen: usize,
        rparen: usize,
    },
    Unary {
        op: UnaryOp,
        op_start: usize,
        x: Box<Expr>,
    },
    Binary {
        x: Box<Expr>,
        op: BinaryOp,
        op_start: usize,
        y: Box<Expr>,
    },
    Call {
        name: Ident,
        distinct: bool,
        star: bool,
        args: Vec<Expr>,
        filter: Option<Box<Expr>>,
        over: Option<Box<WindowSpec>>,
        end: usize,
    },
    Cast {
        start: usize,
        x: Box<Expr>,
        type_name: String,
        end: usize,
    },
    Collate {
        x: Box<Expr>,
        collation: Ident,
    },
    Case {
        start: usize,
        operand: Option<Box<Expr>>,
        blocks: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
        end: usize,
    },
    Exists {
        start: usize,
        not: bool,
        select: Box<SelectStatement>,
        end: usize,
    },
    SelectExpr {
        start: usize,
        select: Box<SelectStatement>,
        end: usize,
    },
    Range {
        x: Box<Expr>,
        not: bool,
        low: Box<Expr>,
        high: Box<Expr>,
    },
    IsNull {
        x: Box<Expr>,
        not: bool,
        end: usize,
    },
    In {
        x: Box<Expr>,
        not: bool,
        rhs: InRhs,
        end: usize,
    },
    Like {
        x: Box<Expr>,
        not: bool,
        op: String,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
    },
    Raise {
        start: usize,
        end: usize,
    },
}

#[derive(Debug, Clone)]
pub enum InRhs {
    List(Vec<Expr>),
    Select(Box<SelectStatement>),
    Table(String),
}

#[derive(Debug, Clone)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderingTerm>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Minus,
    Not,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    Neq,
    Is,
    IsNot,
    Lt,
    Le,
    Gt,
    Ge,
    BitAnd,
    BitOr,
    LShift,
    RShift,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    JsonExtractJson, // ->
    JsonExtractSql,  // ->>
}

impl Expr {
    pub fn start(&self) -> usize {
        match self {
            Expr::Ident(id) => id.start,
            Expr::QualifiedRef { start, .. }
            | Expr::StringLit { start, .. }
            | Expr::NumberLit { start, .. }
            | Expr::BlobLit { start, .. }
            | Expr::BoolLit { start, .. }
            | Expr::NullLit { start, .. }
            | Expr::TimestampLit { start, .. }
            | Expr::Bind { start, .. }
            | Expr::Cast { start, .. }
            | Expr::Case { start, .. }
            | Expr::Exists { start, .. }
            | Expr::SelectExpr { start, .. }
            | Expr::Raise { start, .. } => *start,
            Expr::Paren { lparen, .. } | Expr::ExprList { lparen, .. } => *lparen,
            Expr::Unary { op_start, .. } => *op_start,
            Expr::Binary { x, .. }
            | Expr::Collate { x, .. }
            | Expr::Range { x, .. }
            | Expr::IsNull { x, .. }
            | Expr::In { x, .. }
            | Expr::Like { x, .. } => x.start(),
            Expr::Call { name, .. } => name.start,
        }
    }
}

pub fn parse_select(stmt: &str) -> Option<SelectStatement> {
    let tokens = tokenize(stmt)?;
    let mut p = Parser { tokens, pos: 0 };
    if p.is_eof() {
        return None;
    }
    let sel = p.parse_select_stmt()?;
    while p.eat(&TokenKind::Semi) {}
    if !p.is_eof() {
        return None;
    }
    Some(sel)
}

struct Parser {
    tokens: Vec<LexToken>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &LexToken {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_at(&self, offset: usize) -> &LexToken {
        &self.tokens[(self.pos + offset).min(self.tokens.len() - 1)]
    }

    fn is_eof(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    fn next_tok(&mut self) -> LexToken {
        let t = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if &self.peek().kind == kind {
            self.next_tok();
            true
        } else {
            false
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn is_kw_at(&self, offset: usize, kw: &str) -> bool {
        matches!(&self.peek_at(offset).kind, TokenKind::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.next_tok();
            true
        } else {
            false
        }
    }

    fn parse_select_stmt(&mut self) -> Option<SelectStatement> {
        let mut with = Vec::new();
        if self.eat_kw("WITH") {
            let _ = self.eat_kw("RECURSIVE");
            loop {
                let name = self.parse_ident_any()?.name;
                // Optional CTE column list: cte(a, b)
                if self.eat(&TokenKind::LParen) {
                    loop {
                        let _ = self.parse_ident_any()?;
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    if !self.eat(&TokenKind::RParen) {
                        return None;
                    }
                }
                if !self.eat_kw("AS") {
                    return None;
                }
                if self.eat_kw("NOT") {
                    if !self.eat_kw("MATERIALIZED") {
                        return None;
                    }
                } else {
                    let _ = self.eat_kw("MATERIALIZED");
                }
                if !self.eat(&TokenKind::LParen) {
                    return None;
                }
                let cte_sel = self.parse_select_stmt()?;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                with.push(Cte {
                    name,
                    select: Box::new(cte_sel),
                });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let mut head = self.parse_select_core()?;
        head.with = with;

        // Parse compound SELECT chain right-recursively (tail gets compound)
        let mut chain: Vec<(CompoundOp, SelectStatement)> = Vec::new();
        while let Some(op) = self.eat_compound_op() {
            let branch = self.parse_select_core()?;
            chain.push((op, branch));
        }

        // Trailing ORDER BY / LIMIT / OFFSET apply to the compound statement
        let mut ordering_terms = Vec::new();
        if self.eat_kw("ORDER") {
            if !self.eat_kw("BY") {
                return None;
            }
            loop {
                ordering_terms.push(self.parse_ordering_term()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let mut limit = None;
        let mut offset = None;
        if self.eat_kw("LIMIT") {
            let lim = self.parse_expr()?;
            if self.eat_kw("OFFSET") {
                limit = Some(lim);
                offset = Some(self.parse_expr()?);
            } else if self.eat(&TokenKind::Comma) {
                offset = Some(lim);
                limit = Some(self.parse_expr()?);
            } else {
                limit = Some(lim);
            }
        }

        // Link compound chain onto head (matches rqlite/sql structure where head.Compound is non-nil)
        if !chain.is_empty() {
            let mut iter = chain.into_iter().rev();
            let (mut cur_op, mut cur_sel) = iter.next().unwrap();
            for (prev_op, mut prev_sel) in iter {
                prev_sel.compound = Some(Box::new((cur_op, cur_sel)));
                cur_op = prev_op;
                cur_sel = prev_sel;
            }
            head.compound = Some(Box::new((cur_op, cur_sel)));
        }
        head.ordering_terms = ordering_terms;
        head.limit = limit;
        head.offset = offset;
        Some(head)
    }

    fn eat_compound_op(&mut self) -> Option<CompoundOp> {
        if self.eat_kw("UNION") {
            if self.eat_kw("ALL") {
                Some(CompoundOp::UnionAll)
            } else {
                Some(CompoundOp::Union)
            }
        } else if self.eat_kw("INTERSECT") {
            Some(CompoundOp::Intersect)
        } else if self.eat_kw("EXCEPT") {
            Some(CompoundOp::Except)
        } else {
            None
        }
    }

    fn parse_select_core(&mut self) -> Option<SelectStatement> {
        if self.eat_kw("VALUES") {
            // VALUES (e1, e2), ...
            loop {
                if !self.eat(&TokenKind::LParen) {
                    return None;
                }
                loop {
                    let _ = self.parse_expr()?;
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            return Some(SelectStatement {
                with: Vec::new(),
                columns: Vec::new(),
                source: None,
                where_expr: None,
                group_by: Vec::new(),
                having: None,
                compound: None,
                ordering_terms: Vec::new(),
                limit: None,
                offset: None,
            });
        }
        if !self.eat_kw("SELECT") {
            return None;
        }
        let _ = self.eat_kw("DISTINCT") || self.eat_kw("ALL");

        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_result_column()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        let source = if self.eat_kw("FROM") {
            Some(self.parse_source()?)
        } else {
            None
        };

        let where_expr = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        let mut having = None;
        if self.eat_kw("GROUP") {
            if !self.eat_kw("BY") {
                return None;
            }
            loop {
                group_by.push(self.parse_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            if self.eat_kw("HAVING") {
                having = Some(self.parse_expr()?);
            }
        }

        if self.eat_kw("WINDOW") {
            loop {
                let _ = self.parse_ident_any()?;
                if !self.eat_kw("AS") {
                    return None;
                }
                let _ = self.parse_window_spec()?;
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        Some(SelectStatement {
            with: Vec::new(),
            columns,
            source,
            where_expr,
            group_by,
            having,
            compound: None,
            ordering_terms: Vec::new(),
            limit: None,
            offset: None,
        })
    }

    fn parse_result_column(&mut self) -> Option<ResultColumn> {
        if self.eat(&TokenKind::Star) {
            return Some(ResultColumn {
                star: true,
                expr: None,
                alias: None,
            });
        }
        let expr = self.parse_expr()?;
        if matches!(expr, Expr::QualifiedRef { star: true, .. }) {
            return Some(ResultColumn {
                star: false,
                expr: Some(expr),
                alias: None,
            });
        }
        let alias = if self.eat_kw("AS") || self.is_bare_alias_start() {
            Some(self.parse_alias_ident()?)
        } else {
            None
        };
        Some(ResultColumn {
            star: false,
            expr: Some(expr),
            alias,
        })
    }

    fn is_bare_alias_start(&self) -> bool {
        match &self.peek().kind {
            TokenKind::QuotedIdent(_, _) => true,
            TokenKind::Ident(s) => !is_clause_stopper(s),
            _ => false,
        }
    }

    fn parse_alias_ident(&mut self) -> Option<Ident> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Ident(s) => {
                self.next_tok();
                Some(Ident {
                    name: s,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::QuotedIdent(s, _) => {
                self.next_tok();
                Some(Ident {
                    name: s,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::StringLit(s) => {
                self.next_tok();
                Some(Ident {
                    name: s,
                    start: tok.start,
                    end: tok.end,
                })
            }
            _ => None,
        }
    }

    fn parse_ident_any(&mut self) -> Option<Ident> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Ident(s) => {
                self.next_tok();
                Some(Ident {
                    name: s,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::QuotedIdent(s, _) => {
                self.next_tok();
                Some(Ident {
                    name: s,
                    start: tok.start,
                    end: tok.end,
                })
            }
            _ => None,
        }
    }

    fn parse_source(&mut self) -> Option<Source> {
        let mut left = self.parse_primary_source()?;
        loop {
            if self.eat(&TokenKind::Comma) {
                let right = self.parse_primary_source()?;
                left = Source::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    on: None,
                    using: Vec::new(),
                };
                continue;
            }
            if self.eat_join_operator() {
                let right = self.parse_primary_source()?;
                let mut on = None;
                let mut using = Vec::new();
                if self.eat_kw("ON") {
                    on = Some(self.parse_expr()?);
                } else if self.eat_kw("USING") {
                    if !self.eat(&TokenKind::LParen) {
                        return None;
                    }
                    loop {
                        using.push(self.parse_ident_any()?.name);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    if !self.eat(&TokenKind::RParen) {
                        return None;
                    }
                }
                left = Source::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    on,
                    using,
                };
                continue;
            }
            break;
        }
        Some(left)
    }

    fn eat_join_operator(&mut self) -> bool {
        let saved = self.pos;
        let _ = self.eat_kw("NATURAL");
        if self.eat_kw("LEFT") || self.eat_kw("RIGHT") || self.eat_kw("FULL") {
            let _ = self.eat_kw("OUTER");
        } else {
            let _ = self.eat_kw("INNER") || self.eat_kw("CROSS");
        }
        if self.eat_kw("JOIN") {
            true
        } else {
            self.pos = saved;
            false
        }
    }

    fn parse_primary_source(&mut self) -> Option<Source> {
        if self.eat(&TokenKind::LParen) {
            if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                let sel = self.parse_select_stmt()?;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                let alias = self.parse_optional_table_alias()?;
                return Some(Source::Subquery {
                    select: Box::new(sel),
                    alias,
                });
            }
            let inner = self.parse_source()?;
            if !self.eat(&TokenKind::RParen) {
                return None;
            }
            return Some(Source::Paren(Box::new(inner)));
        }

        let first = self.parse_table_ident()?;
        let (schema, name) = if self.eat(&TokenKind::Dot) {
            (Some(first.name), self.parse_table_ident()?.name)
        } else {
            (None, first.name)
        };
        let mut args = Vec::new();
        if self.eat(&TokenKind::LParen) && !self.eat(&TokenKind::RParen) {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            if !self.eat(&TokenKind::RParen) {
                return None;
            }
        }
        let alias = self.parse_optional_table_alias()?;
        if self.eat_kw("INDEXED") {
            if !self.eat_kw("BY") {
                return None;
            }
            let _ = self.parse_ident_any()?;
        } else if self.is_kw("NOT") && self.is_kw_at(1, "INDEXED") {
            self.next_tok();
            self.next_tok();
        }
        Some(Source::Table {
            schema,
            name,
            alias,
            args,
        })
    }

    fn parse_table_ident(&mut self) -> Option<Ident> {
        match &self.peek().kind {
            TokenKind::Ident(s) if !is_table_reserved(s) => self.parse_ident_any(),
            TokenKind::QuotedIdent(_, _) => self.parse_ident_any(),
            _ => None,
        }
    }

    fn parse_optional_table_alias(&mut self) -> Option<Option<String>> {
        if self.eat_kw("AS") {
            return Some(Some(self.parse_ident_any()?.name));
        }
        match &self.peek().kind {
            TokenKind::QuotedIdent(_, _) => Some(Some(self.parse_ident_any()?.name)),
            TokenKind::Ident(s) if !is_table_alias_stopper(s) => {
                Some(Some(self.parse_ident_any()?.name))
            }
            _ => Some(None),
        }
    }

    fn parse_ordering_term(&mut self) -> Option<OrderingTerm> {
        let expr = self.parse_expr()?;
        let desc = if self.eat_kw("DESC") {
            true
        } else {
            let _ = self.eat_kw("ASC");
            false
        };
        let nulls_first = if self.eat_kw("NULLS") {
            if self.eat_kw("FIRST") {
                Some(true)
            } else if self.eat_kw("LAST") {
                Some(false)
            } else {
                return None;
            }
        } else {
            None
        };
        Some(OrderingTerm {
            expr,
            desc,
            nulls_first,
        })
    }

    fn parse_expr(&mut self) -> Option<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_and()?;
        while self.is_kw("OR") {
            let op_start = self.next_tok().start;
            let rhs = self.parse_and()?;
            lhs = Expr::Binary {
                x: Box::new(lhs),
                op: BinaryOp::Or,
                op_start,
                y: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_and(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_not()?;
        while self.is_kw("AND") {
            let op_start = self.next_tok().start;
            let rhs = self.parse_not()?;
            lhs = Expr::Binary {
                x: Box::new(lhs),
                op: BinaryOp::And,
                op_start,
                y: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_not(&mut self) -> Option<Expr> {
        if self.is_kw("NOT") {
            if self.is_kw_at(1, "EXISTS") {
                return self.parse_primary();
            }
            let op_start = self.next_tok().start;
            let x = self.parse_not()?;
            return Some(Expr::Unary {
                op: UnaryOp::Not,
                op_start,
                x: Box::new(x),
            });
        }
        self.parse_eq()
    }

    fn parse_eq(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_cmp()?;
        loop {
            match &self.peek().kind {
                TokenKind::Eq => {
                    let op_start = self.next_tok().start;
                    let rhs = self.parse_cmp()?;
                    lhs = Expr::Binary {
                        x: Box::new(lhs),
                        op: BinaryOp::Eq,
                        op_start,
                        y: Box::new(rhs),
                    };
                }
                TokenKind::Neq => {
                    let op_start = self.next_tok().start;
                    let rhs = self.parse_cmp()?;
                    lhs = Expr::Binary {
                        x: Box::new(lhs),
                        op: BinaryOp::Neq,
                        op_start,
                        y: Box::new(rhs),
                    };
                }
                _ if self.is_kw("ISNULL") => {
                    let end = self.next_tok().end;
                    lhs = Expr::IsNull {
                        x: Box::new(lhs),
                        not: false,
                        end,
                    };
                }
                _ if self.is_kw("NOTNULL") => {
                    let end = self.next_tok().end;
                    lhs = Expr::IsNull {
                        x: Box::new(lhs),
                        not: true,
                        end,
                    };
                }
                _ if self.is_kw("IS") => {
                    let op_start = self.next_tok().start;
                    let not = self.eat_kw("NOT");
                    if self.is_kw("NULL") {
                        let end = self.next_tok().end;
                        lhs = Expr::IsNull {
                            x: Box::new(lhs),
                            not,
                            end,
                        };
                    } else {
                        if self.eat_kw("DISTINCT") && !self.eat_kw("FROM") {
                            return None;
                        }
                        let rhs = self.parse_cmp()?;
                        lhs = Expr::Binary {
                            x: Box::new(lhs),
                            op: if not { BinaryOp::IsNot } else { BinaryOp::Is },
                            op_start,
                            y: Box::new(rhs),
                        };
                    }
                }
                _ if self.is_kw("NOT") && self.is_kw_at(1, "NULL") => {
                    self.next_tok();
                    let end = self.next_tok().end;
                    lhs = Expr::IsNull {
                        x: Box::new(lhs),
                        not: true,
                        end,
                    };
                }
                _ if self.is_kw("IN") || (self.is_kw("NOT") && self.is_kw_at(1, "IN")) => {
                    let not = self.eat_kw("NOT");
                    let _ = self.eat_kw("IN");
                    lhs = self.parse_in_rhs(lhs, not)?;
                }
                _ if self.is_kw("BETWEEN")
                    || (self.is_kw("NOT") && self.is_kw_at(1, "BETWEEN")) =>
                {
                    let not = self.eat_kw("NOT");
                    let _ = self.eat_kw("BETWEEN");
                    let low = self.parse_cmp()?;
                    if !self.eat_kw("AND") {
                        return None;
                    }
                    let high = self.parse_cmp()?;
                    lhs = Expr::Range {
                        x: Box::new(lhs),
                        not,
                        low: Box::new(low),
                        high: Box::new(high),
                    };
                }
                _ if self.is_like_op(0) || (self.is_kw("NOT") && self.is_like_op(1)) => {
                    let not = self.eat_kw("NOT");
                    let op = match self.next_tok().kind {
                        TokenKind::Ident(s) => s.to_uppercase(),
                        _ => return None,
                    };
                    let pattern = self.parse_cmp()?;
                    let escape = if self.eat_kw("ESCAPE") {
                        Some(Box::new(self.parse_cmp()?))
                    } else {
                        None
                    };
                    lhs = Expr::Like {
                        x: Box::new(lhs),
                        not,
                        op,
                        pattern: Box::new(pattern),
                        escape,
                    };
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn is_like_op(&self, offset: usize) -> bool {
        self.is_kw_at(offset, "LIKE")
            || self.is_kw_at(offset, "GLOB")
            || self.is_kw_at(offset, "MATCH")
            || self.is_kw_at(offset, "REGEXP")
    }

    fn parse_in_rhs(&mut self, lhs: Expr, not: bool) -> Option<Expr> {
        if self.eat(&TokenKind::LParen) {
            if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                let sel = self.parse_select_stmt()?;
                let end = self.peek().end;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                return Some(Expr::In {
                    x: Box::new(lhs),
                    not,
                    rhs: InRhs::Select(Box::new(sel)),
                    end,
                });
            }
            let mut list = Vec::new();
            if !matches!(self.peek().kind, TokenKind::RParen) {
                loop {
                    list.push(self.parse_expr()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            let end = self.peek().end;
            if !self.eat(&TokenKind::RParen) {
                return None;
            }
            return Some(Expr::In {
                x: Box::new(lhs),
                not,
                rhs: InRhs::List(list),
                end,
            });
        }
        let tbl = self.parse_ident_any()?;
        let mut name = tbl.name;
        let mut end = tbl.end;
        if self.eat(&TokenKind::Dot) {
            let t2 = self.parse_ident_any()?;
            name.push('.');
            name.push_str(&t2.name);
            end = t2.end;
        }
        Some(Expr::In {
            x: Box::new(lhs),
            not,
            rhs: InRhs::Table(name),
            end,
        })
    }

    fn parse_cmp(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_bit()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Lt => BinaryOp::Lt,
                TokenKind::Le => BinaryOp::Le,
                TokenKind::Gt => BinaryOp::Gt,
                TokenKind::Ge => BinaryOp::Ge,
                _ => break,
            };
            let op_start = self.next_tok().start;
            let rhs = self.parse_bit()?;
            lhs = Expr::Binary {
                x: Box::new(lhs),
                op,
                op_start,
                y: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_bit(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::BitAnd => BinaryOp::BitAnd,
                TokenKind::BitOr => BinaryOp::BitOr,
                TokenKind::LShift => BinaryOp::LShift,
                TokenKind::RShift => BinaryOp::RShift,
                _ => break,
            };
            let op_start = self.next_tok().start;
            let rhs = self.parse_add()?;
            lhs = Expr::Binary {
                x: Box::new(lhs),
                op,
                op_start,
                y: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_add(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            let op_start = self.next_tok().start;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary {
                x: Box::new(lhs),
                op,
                op_start,
                y: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_mul(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_concat_arrow()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                TokenKind::Percent => BinaryOp::Mod,
                _ => break,
            };
            let op_start = self.next_tok().start;
            let rhs = self.parse_concat_arrow()?;
            lhs = Expr::Binary {
                x: Box::new(lhs),
                op,
                op_start,
                y: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_concat_arrow(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_collate()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Concat => BinaryOp::Concat,
                TokenKind::Arrow => BinaryOp::JsonExtractJson,
                TokenKind::Arrow2 => BinaryOp::JsonExtractSql,
                _ => break,
            };
            let op_start = self.next_tok().start;
            let rhs = self.parse_collate()?;
            lhs = Expr::Binary {
                x: Box::new(lhs),
                op,
                op_start,
                y: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_collate(&mut self) -> Option<Expr> {
        let mut expr = self.parse_unary()?;
        while self.eat_kw("COLLATE") {
            let collation = self.parse_ident_any()?;
            expr = Expr::Collate {
                x: Box::new(expr),
                collation,
            };
        }
        Some(expr)
    }

    fn parse_unary(&mut self) -> Option<Expr> {
        match self.peek().kind {
            TokenKind::Plus => {
                let op_start = self.next_tok().start;
                let x = self.parse_unary()?;
                Some(Expr::Unary {
                    op: UnaryOp::Plus,
                    op_start,
                    x: Box::new(x),
                })
            }
            TokenKind::Minus => {
                let op_start = self.next_tok().start;
                let x = self.parse_unary()?;
                Some(Expr::Unary {
                    op: UnaryOp::Minus,
                    op_start,
                    x: Box::new(x),
                })
            }
            TokenKind::BitNot => {
                let op_start = self.next_tok().start;
                let x = self.parse_unary()?;
                Some(Expr::Unary {
                    op: UnaryOp::BitNot,
                    op_start,
                    x: Box::new(x),
                })
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Option<Expr> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::StringLit(v) => {
                self.next_tok();
                Some(Expr::StringLit {
                    value: v,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::NumberLit(v) => {
                self.next_tok();
                Some(Expr::NumberLit {
                    value: v,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::BlobLit(v) => {
                self.next_tok();
                Some(Expr::BlobLit {
                    value: v,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::Bind(name) => {
                self.next_tok();
                Some(Expr::Bind {
                    name,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::LParen => {
                let lparen = self.next_tok().start;
                if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                    let sel = self.parse_select_stmt()?;
                    let end = self.peek().end;
                    if !self.eat(&TokenKind::RParen) {
                        return None;
                    }
                    return Some(Expr::SelectExpr {
                        start: lparen,
                        select: Box::new(sel),
                        end,
                    });
                }
                let first = self.parse_expr()?;
                if self.eat(&TokenKind::Comma) {
                    let mut exprs = vec![first];
                    loop {
                        exprs.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    let rparen = self.peek().start;
                    if !self.eat(&TokenKind::RParen) {
                        return None;
                    }
                    return Some(Expr::ExprList {
                        exprs,
                        lparen,
                        rparen,
                    });
                }
                let rparen = self.peek().start;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                Some(Expr::Paren {
                    inner: Box::new(first),
                    lparen,
                    rparen,
                })
            }
            TokenKind::Ident(ref s) if s.eq_ignore_ascii_case("NULL") => {
                self.next_tok();
                Some(Expr::NullLit {
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::Ident(ref s)
                if s.eq_ignore_ascii_case("TRUE") || s.eq_ignore_ascii_case("FALSE") =>
            {
                let value = s.eq_ignore_ascii_case("TRUE");
                self.next_tok();
                Some(Expr::BoolLit {
                    value,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::Ident(ref s)
                if s.eq_ignore_ascii_case("CURRENT_TIME")
                    || s.eq_ignore_ascii_case("CURRENT_DATE")
                    || s.eq_ignore_ascii_case("CURRENT_TIMESTAMP") =>
            {
                let value = s.to_uppercase();
                self.next_tok();
                Some(Expr::TimestampLit {
                    value,
                    start: tok.start,
                    end: tok.end,
                })
            }
            TokenKind::Ident(ref s) if s.eq_ignore_ascii_case("CASE") => {
                let start = self.next_tok().start;
                let operand = if !self.is_kw("WHEN") {
                    Some(Box::new(self.parse_expr()?))
                } else {
                    None
                };
                let mut blocks = Vec::new();
                while self.eat_kw("WHEN") {
                    let cond = self.parse_expr()?;
                    if !self.eat_kw("THEN") {
                        return None;
                    }
                    let result = self.parse_expr()?;
                    blocks.push((cond, result));
                }
                if blocks.is_empty() {
                    return None;
                }
                let else_expr = if self.eat_kw("ELSE") {
                    Some(Box::new(self.parse_expr()?))
                } else {
                    None
                };
                let end = self.peek().end;
                if !self.eat_kw("END") {
                    return None;
                }
                Some(Expr::Case {
                    start,
                    operand,
                    blocks,
                    else_expr,
                    end,
                })
            }
            TokenKind::Ident(ref s) if s.eq_ignore_ascii_case("CAST") => {
                let start = self.next_tok().start;
                if !self.eat(&TokenKind::LParen) {
                    return None;
                }
                let x = self.parse_expr()?;
                if !self.eat_kw("AS") {
                    return None;
                }
                let mut type_parts = Vec::new();
                while let Some(id) = self.parse_ident_any() {
                    type_parts.push(id.name.to_uppercase());
                }
                if type_parts.is_empty() {
                    return None;
                }
                if self.eat(&TokenKind::LParen) {
                    // Optional precision e.g. VARCHAR(255)
                    while !matches!(self.peek().kind, TokenKind::RParen | TokenKind::Eof) {
                        self.next_tok();
                    }
                    if !self.eat(&TokenKind::RParen) {
                        return None;
                    }
                }
                let end = self.peek().end;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                Some(Expr::Cast {
                    start,
                    x: Box::new(x),
                    type_name: type_parts.join(" "),
                    end,
                })
            }
            TokenKind::Ident(ref s)
                if s.eq_ignore_ascii_case("EXISTS")
                    || (s.eq_ignore_ascii_case("NOT") && self.is_kw_at(1, "EXISTS")) =>
            {
                let start = self.peek().start;
                let not = self.eat_kw("NOT");
                if !self.eat_kw("EXISTS") {
                    return None;
                }
                if !self.eat(&TokenKind::LParen) {
                    return None;
                }
                let sel = self.parse_select_stmt()?;
                let end = self.peek().end;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                Some(Expr::Exists {
                    start,
                    not,
                    select: Box::new(sel),
                    end,
                })
            }
            TokenKind::Ident(ref s) if s.eq_ignore_ascii_case("RAISE") => {
                let start = self.next_tok().start;
                if !self.eat(&TokenKind::LParen) {
                    return None;
                }
                while !matches!(self.peek().kind, TokenKind::RParen | TokenKind::Eof) {
                    self.next_tok();
                }
                let end = self.peek().end;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                Some(Expr::Raise { start, end })
            }
            TokenKind::Ident(ref s) if !is_expr_reserved(s) => self.parse_ident_or_call(),
            TokenKind::QuotedIdent(_, _) => self.parse_ident_or_call(),
            _ => None,
        }
    }

    fn parse_ident_or_call(&mut self) -> Option<Expr> {
        let first = self.parse_ident_any()?;
        // Function call
        if self.eat(&TokenKind::LParen) {
            let mut distinct = false;
            let mut star = false;
            let mut args = Vec::new();
            if !matches!(self.peek().kind, TokenKind::RParen) {
                if self.eat(&TokenKind::Star) {
                    star = true;
                } else {
                    distinct = self.eat_kw("DISTINCT");
                    loop {
                        args.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    // Optional ORDER BY inside aggregate call (SQLite 3.44+)
                    if self.eat_kw("ORDER") {
                        if !self.eat_kw("BY") {
                            return None;
                        }
                        loop {
                            let _ = self.parse_ordering_term()?;
                            if !self.eat(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                }
            }
            let mut end = self.peek().end;
            if !self.eat(&TokenKind::RParen) {
                return None;
            }
            let filter = if self.eat_kw("FILTER") {
                if !self.eat(&TokenKind::LParen) || !self.eat_kw("WHERE") {
                    return None;
                }
                let f = self.parse_expr()?;
                end = self.peek().end;
                if !self.eat(&TokenKind::RParen) {
                    return None;
                }
                Some(Box::new(f))
            } else {
                None
            };
            let over = if self.eat_kw("OVER") {
                if matches!(self.peek().kind, TokenKind::LParen) {
                    let (w, wend) = self.parse_window_spec()?;
                    end = wend;
                    Some(Box::new(w))
                } else {
                    let wname = self.parse_ident_any()?;
                    end = wname.end;
                    Some(Box::new(WindowSpec {
                        partition_by: Vec::new(),
                        order_by: Vec::new(),
                    }))
                }
            } else {
                None
            };
            return Some(Expr::Call {
                name: first,
                distinct,
                star,
                args,
                filter,
                over,
                end,
            });
        }

        // Qualified reference: table.col or table.* or schema.table.col or schema.table.*
        if self.eat(&TokenKind::Dot) {
            let start = first.start;
            if self.eat(&TokenKind::Star) {
                let end = self.tokens[self.pos - 1].end;
                return Some(Expr::QualifiedRef {
                    schema: None,
                    table: first,
                    column: None,
                    star: true,
                    start,
                    end,
                });
            }
            let second = self.parse_ident_any()?;
            if self.eat(&TokenKind::Dot) {
                if self.eat(&TokenKind::Star) {
                    let end = self.tokens[self.pos - 1].end;
                    return Some(Expr::QualifiedRef {
                        schema: Some(first),
                        table: second,
                        column: None,
                        star: true,
                        start,
                        end,
                    });
                }
                let third = self.parse_ident_any()?;
                let end = third.end;
                return Some(Expr::QualifiedRef {
                    schema: Some(first),
                    table: second,
                    column: Some(third),
                    star: false,
                    start,
                    end,
                });
            }
            let end = second.end;
            return Some(Expr::QualifiedRef {
                schema: None,
                table: first,
                column: Some(second),
                star: false,
                start,
                end,
            });
        }

        Some(Expr::Ident(first))
    }

    fn parse_window_spec(&mut self) -> Option<(WindowSpec, usize)> {
        if !self.eat(&TokenKind::LParen) {
            return None;
        }
        let mut partition_by = Vec::new();
        let mut order_by = Vec::new();
        if self.eat_kw("PARTITION") {
            if !self.eat_kw("BY") {
                return None;
            }
            loop {
                partition_by.push(self.parse_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        if self.eat_kw("ORDER") {
            if !self.eat_kw("BY") {
                return None;
            }
            loop {
                order_by.push(self.parse_ordering_term()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        // Skip optional frame spec (ROWS/RANGE/GROUPS ...)
        if self.is_kw("ROWS") || self.is_kw("RANGE") || self.is_kw("GROUPS") {
            let mut depth = 0usize;
            while !self.is_eof() {
                match self.peek().kind {
                    TokenKind::LParen => {
                        depth += 1;
                        self.next_tok();
                    }
                    TokenKind::RParen if depth == 0 => break,
                    TokenKind::RParen => {
                        depth -= 1;
                        self.next_tok();
                    }
                    _ => {
                        self.next_tok();
                    }
                }
            }
        }
        let end = self.peek().end;
        if !self.eat(&TokenKind::RParen) {
            return None;
        }
        Some((
            WindowSpec {
                partition_by,
                order_by,
            },
            end,
        ))
    }
}

fn is_clause_stopper(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "WINDOW"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "AS"
            | "INTO"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
    )
}

fn is_table_reserved(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "SELECT"
            | "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "JOIN"
            | "ON"
            | "USING"
            | "SET"
            | "VALUES"
    )
}

fn is_table_alias_stopper(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "WHERE"
            | "GROUP"
            | "HAVING"
            | "WINDOW"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "ON"
            | "USING"
            | "INDEXED"
            | "NOT"
            | "SET"
    )
}

fn is_expr_reserved(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "SELECT"
            | "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "JOIN"
            | "ON"
            | "USING"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
            | "AND"
            | "OR"
            | "NOT"
            | "AS"
            | "INTO"
            | "VALUES"
            | "SET"
    )
}

/// Canonical string form of an expression with every identifier lowercased
/// (recursing into scalar subqueries), matching `compoundExpressionKey` in Go.
pub fn compound_expression_key(expr: &Expr) -> String {
    let mut out = String::new();
    fmt_expr_folded(expr, &mut out);
    out
}

fn fmt_select_folded(sel: &SelectStatement, out: &mut String) {
    if !sel.with.is_empty() {
        out.push_str("WITH ");
        for (i, cte) in sel.with.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&cte.name.to_lowercase());
            out.push_str(" AS (");
            fmt_select_folded(&cte.select, out);
            out.push(')');
        }
        out.push(' ');
    }
    out.push_str("SELECT ");
    for (i, col) in sel.columns.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if col.star {
            out.push('*');
        } else if let Some(ref e) = col.expr {
            fmt_expr_folded(e, out);
            if let Some(ref a) = col.alias {
                out.push_str(" AS ");
                out.push_str(&a.name.to_lowercase());
            }
        }
    }
    if let Some(ref src) = sel.source {
        out.push_str(" FROM ");
        fmt_source_folded(src, out);
    }
    if let Some(ref w) = sel.where_expr {
        out.push_str(" WHERE ");
        fmt_expr_folded(w, out);
    }
    if !sel.group_by.is_empty() {
        out.push_str(" GROUP BY ");
        for (i, g) in sel.group_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            fmt_expr_folded(g, out);
        }
    }
    if let Some(ref h) = sel.having {
        out.push_str(" HAVING ");
        fmt_expr_folded(h, out);
    }
    if let Some(ref comp) = sel.compound {
        let (op, ref rhs) = **comp;
        out.push(' ');
        out.push_str(match op {
            CompoundOp::Union => "UNION",
            CompoundOp::UnionAll => "UNION ALL",
            CompoundOp::Intersect => "INTERSECT",
            CompoundOp::Except => "EXCEPT",
        });
        out.push(' ');
        fmt_select_folded(rhs, out);
    }
    if !sel.ordering_terms.is_empty() {
        out.push_str(" ORDER BY ");
        for (i, t) in sel.ordering_terms.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            fmt_expr_folded(&t.expr, out);
            if t.desc {
                out.push_str(" DESC");
            }
        }
    }
    if let Some(ref lim) = sel.limit {
        out.push_str(" LIMIT ");
        fmt_expr_folded(lim, out);
    }
    if let Some(ref off) = sel.offset {
        out.push_str(" OFFSET ");
        fmt_expr_folded(off, out);
    }
}

fn fmt_source_folded(src: &Source, out: &mut String) {
    match src {
        Source::Table {
            schema,
            name,
            alias,
            args,
        } => {
            if let Some(s) = schema {
                out.push_str(&s.to_lowercase());
                out.push('.');
            }
            out.push_str(&name.to_lowercase());
            if !args.is_empty() {
                out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    fmt_expr_folded(a, out);
                }
                out.push(')');
            }
            if let Some(a) = alias {
                out.push_str(" AS ");
                out.push_str(&a.to_lowercase());
            }
        }
        Source::Subquery { select, alias } => {
            out.push('(');
            fmt_select_folded(select, out);
            out.push(')');
            if let Some(a) = alias {
                out.push_str(" AS ");
                out.push_str(&a.to_lowercase());
            }
        }
        Source::Paren(inner) => {
            out.push('(');
            fmt_source_folded(inner, out);
            out.push(')');
        }
        Source::Join {
            left,
            right,
            on,
            using,
        } => {
            fmt_source_folded(left, out);
            out.push_str(" JOIN ");
            fmt_source_folded(right, out);
            if let Some(e) = on {
                out.push_str(" ON ");
                fmt_expr_folded(e, out);
            }
            if !using.is_empty() {
                out.push_str(" USING (");
                for (i, u) in using.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&u.to_lowercase());
                }
                out.push(')');
            }
        }
    }
}

fn fmt_expr_folded(expr: &Expr, out: &mut String) {
    match expr {
        Expr::Ident(id) => out.push_str(&id.name.to_lowercase()),
        Expr::QualifiedRef {
            schema,
            table,
            column,
            star,
            ..
        } => {
            if let Some(s) = schema {
                out.push_str(&s.name.to_lowercase());
                out.push('.');
            }
            out.push_str(&table.name.to_lowercase());
            out.push('.');
            if *star {
                out.push('*');
            } else if let Some(c) = column {
                out.push_str(&c.name.to_lowercase());
            }
        }
        Expr::StringLit { value, .. } => {
            out.push('\'');
            out.push_str(&value.replace('\'', "''"));
            out.push('\'');
        }
        Expr::NumberLit { value, .. } => out.push_str(value),
        Expr::BlobLit { value, .. } => {
            out.push_str("x'");
            out.push_str(value);
            out.push('\'');
        }
        Expr::BoolLit { value, .. } => out.push_str(if *value { "TRUE" } else { "FALSE" }),
        Expr::NullLit { .. } => out.push_str("NULL"),
        Expr::TimestampLit { value, .. } => out.push_str(value),
        Expr::Bind { name, .. } => out.push_str(name),
        Expr::Paren { inner, .. } => {
            out.push('(');
            fmt_expr_folded(inner, out);
            out.push(')');
        }
        Expr::ExprList { exprs, .. } => {
            out.push('(');
            for (i, e) in exprs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_expr_folded(e, out);
            }
            out.push(')');
        }
        Expr::Unary { op, x, .. } => {
            match op {
                UnaryOp::Plus => out.push('+'),
                UnaryOp::Minus => out.push('-'),
                UnaryOp::BitNot => out.push('~'),
                UnaryOp::Not => out.push_str("NOT "),
            }
            fmt_expr_folded(x, out);
        }
        Expr::Binary { x, op, y, .. } => {
            fmt_expr_folded(x, out);
            out.push(' ');
            out.push_str(match op {
                BinaryOp::Or => "OR",
                BinaryOp::And => "AND",
                BinaryOp::Eq => "=",
                BinaryOp::Neq => "!=",
                BinaryOp::Is => "IS",
                BinaryOp::IsNot => "IS NOT",
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                BinaryOp::BitAnd => "&",
                BinaryOp::BitOr => "|",
                BinaryOp::LShift => "<<",
                BinaryOp::RShift => ">>",
                BinaryOp::Add => "+",
                BinaryOp::Sub => "-",
                BinaryOp::Mul => "*",
                BinaryOp::Div => "/",
                BinaryOp::Mod => "%",
                BinaryOp::Concat => "||",
                BinaryOp::JsonExtractJson => "->",
                BinaryOp::JsonExtractSql => "->>",
            });
            out.push(' ');
            fmt_expr_folded(y, out);
        }
        Expr::Call {
            name,
            distinct,
            star,
            args,
            filter,
            ..
        } => {
            out.push_str(&name.name.to_lowercase());
            out.push('(');
            if *star {
                out.push('*');
            } else {
                if *distinct {
                    out.push_str("DISTINCT ");
                }
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    fmt_expr_folded(a, out);
                }
            }
            out.push(')');
            if let Some(f) = filter {
                out.push_str(" FILTER (WHERE ");
                fmt_expr_folded(f, out);
                out.push(')');
            }
        }
        Expr::Cast { x, type_name, .. } => {
            out.push_str("CAST(");
            fmt_expr_folded(x, out);
            out.push_str(" AS ");
            out.push_str(type_name);
            out.push(')');
        }
        Expr::Collate { x, collation } => {
            fmt_expr_folded(x, out);
            out.push_str(" COLLATE ");
            out.push_str(&collation.name.to_lowercase());
        }
        Expr::Case {
            operand,
            blocks,
            else_expr,
            ..
        } => {
            out.push_str("CASE");
            if let Some(op) = operand {
                out.push(' ');
                fmt_expr_folded(op, out);
            }
            for (c, r) in blocks {
                out.push_str(" WHEN ");
                fmt_expr_folded(c, out);
                out.push_str(" THEN ");
                fmt_expr_folded(r, out);
            }
            if let Some(e) = else_expr {
                out.push_str(" ELSE ");
                fmt_expr_folded(e, out);
            }
            out.push_str(" END");
        }
        Expr::Exists { not, select, .. } => {
            if *not {
                out.push_str("NOT ");
            }
            out.push_str("EXISTS (");
            fmt_select_folded(select, out);
            out.push(')');
        }
        Expr::SelectExpr { select, .. } => {
            out.push('(');
            fmt_select_folded(select, out);
            out.push(')');
        }
        Expr::Range { x, not, low, high } => {
            fmt_expr_folded(x, out);
            if *not {
                out.push_str(" NOT");
            }
            out.push_str(" BETWEEN ");
            fmt_expr_folded(low, out);
            out.push_str(" AND ");
            fmt_expr_folded(high, out);
        }
        Expr::IsNull { x, not, .. } => {
            fmt_expr_folded(x, out);
            if *not {
                out.push_str(" NOT NULL");
            } else {
                out.push_str(" IS NULL");
            }
        }
        Expr::In { x, not, rhs, .. } => {
            fmt_expr_folded(x, out);
            if *not {
                out.push_str(" NOT");
            }
            out.push_str(" IN ");
            match rhs {
                InRhs::List(list) => {
                    out.push('(');
                    for (i, e) in list.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        fmt_expr_folded(e, out);
                    }
                    out.push(')');
                }
                InRhs::Select(sel) => {
                    out.push('(');
                    fmt_select_folded(sel, out);
                    out.push(')');
                }
                InRhs::Table(name) => out.push_str(&name.to_lowercase()),
            }
        }
        Expr::Like {
            x,
            not,
            op,
            pattern,
            escape,
        } => {
            fmt_expr_folded(x, out);
            if *not {
                out.push_str(" NOT");
            }
            out.push(' ');
            out.push_str(op);
            out.push(' ');
            fmt_expr_folded(pattern, out);
            if let Some(esc) = escape {
                out.push_str(" ESCAPE ");
                fmt_expr_folded(esc, out);
            }
        }
        Expr::Raise { .. } => out.push_str("RAISE(...)"),
    }
}
