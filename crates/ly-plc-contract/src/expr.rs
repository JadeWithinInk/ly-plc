//! 约束表达式。语法：
//! - 比较 `== != < <= > >=`，逻辑 `&& || !`，括号；`!` 作用于其后的整个比较，`!a == 1` 即 `!(a == 1)`；
//!   优先级从高到低为比较、`!`、`&&`、`||`；
//! - 操作数：信号名、枚举名、`true` / `false`、整数（`-3`）、小数（`0.5`、`-1.25`，小数点两侧都要有数字，
//!   不支持指数）、字符串（单引号或双引号括起，不支持转义，不能同时含两种引号）；
//! - 嵌套（`!` 与括号）不超过 [`MAX_DEPTH`] 层。

use std::fmt;

use ly_plc::{DataType, PlcValue};

use crate::schema::{Contract, IntRange};

pub const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Or(Vec<Expr>),
    And(Vec<Expr>),
    Not(Box<Expr>),
    Cmp(CmpOp, Operand, Operand),
    Truth(Operand),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Operand {
    Name(String),
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl fmt::Display for CmpOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Name(String),
    Int(i64),
    Float(f64),
    Str(String),
    Op(&'static str),
    Open,
    Close,
}

const OPS: [&str; 10] = ["==", "!=", "<=", ">=", "&&", "||", "<", ">", "!", "-"];

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Token::Name(chars[start..i].iter().collect()));
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let s: String = chars[start..i].iter().collect();
            let bad = || format!("无法识别的数字「{s}」");
            out.push(if s.contains('.') {
                let (whole, frac) = s.split_once('.').unwrap();
                if frac.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) || whole.is_empty()
                {
                    return Err(bad());
                }
                Token::Float(s.parse().map_err(|_| bad())?)
            } else {
                Token::Int(s.parse().map_err(|_| format!("整数「{s}」超出范围"))?)
            });
            continue;
        }
        if c == '\'' || c == '"' {
            let start = i + 1;
            let end = chars[start..]
                .iter()
                .position(|&x| x == c)
                .ok_or("字符串缺少结束引号")?;
            out.push(Token::Str(chars[start..start + end].iter().collect()));
            i = start + end + 1;
            continue;
        }
        if c == '(' || c == ')' {
            out.push(if c == '(' { Token::Open } else { Token::Close });
            i += 1;
            continue;
        }
        let rest: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        let op = OPS
            .iter()
            .find(|op| rest.starts_with(**op))
            .ok_or_else(|| format!("无法识别的字符「{c}」"))?;
        out.push(Token::Op(op));
        i += op.chars().count();
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn eat_op(&mut self, op: &str) -> bool {
        if matches!(self.peek(), Some(Token::Op(o)) if *o == op) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(format!("嵌套超过 {MAX_DEPTH} 层"));
        }
        Ok(())
    }

    fn or(&mut self) -> Result<Expr, String> {
        let mut items = vec![self.and()?];
        while self.eat_op("||") {
            items.push(self.and()?);
        }
        Ok(if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Expr::Or(items)
        })
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut items = vec![self.not()?];
        while self.eat_op("&&") {
            items.push(self.not()?);
        }
        Ok(if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Expr::And(items)
        })
    }

    fn not(&mut self) -> Result<Expr, String> {
        if self.eat_op("!") {
            self.enter()?;
            let inner = self.not()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(inner)));
        }
        if self.peek() == Some(&Token::Open) {
            self.pos += 1;
            self.enter()?;
            let inner = self.or()?;
            self.depth -= 1;
            if self.peek() != Some(&Token::Close) {
                return Err("缺少右括号".into());
            }
            self.pos += 1;
            return Ok(inner);
        }
        let left = self.operand()?;
        let op = match self.peek() {
            Some(Token::Op("==")) => CmpOp::Eq,
            Some(Token::Op("!=")) => CmpOp::Ne,
            Some(Token::Op("<")) => CmpOp::Lt,
            Some(Token::Op("<=")) => CmpOp::Le,
            Some(Token::Op(">")) => CmpOp::Gt,
            Some(Token::Op(">=")) => CmpOp::Ge,
            _ => return Ok(Expr::Truth(left)),
        };
        self.pos += 1;
        Ok(Expr::Cmp(op, left, self.operand()?))
    }

    fn operand(&mut self) -> Result<Operand, String> {
        let negative = self.eat_op("-");
        let token = self.peek().cloned().ok_or("表达式不完整")?;
        self.pos += 1;
        match (token, negative) {
            (Token::Int(n), neg) => Ok(Operand::Int(if neg { -n } else { n })),
            (Token::Float(n), neg) => Ok(Operand::Float(if neg { -n } else { n })),
            (_, true) => Err("负号后应为数字".into()),
            (Token::Name(n), _) if n == "true" => Ok(Operand::Bool(true)),
            (Token::Name(n), _) if n == "false" => Ok(Operand::Bool(false)),
            (Token::Name(n), _) => Ok(Operand::Name(n)),
            (Token::Str(s), _) => Ok(Operand::Str(s)),
            (t, _) => Err(format!("此处应为操作数，收到 {t:?}")),
        }
    }
}

pub fn parse(text: &str) -> Result<Expr, String> {
    let mut p = Parser {
        tokens: tokenize(text)?,
        pos: 0,
        depth: 0,
    };
    if p.tokens.is_empty() {
        return Err("表达式为空".into());
    }
    let expr = p.or()?;
    if p.pos != p.tokens.len() {
        return Err(format!("多余的内容：{:?}", &p.tokens[p.pos..]));
    }
    Ok(expr)
}

/// 已对照约定解析过名字与类型的表达式，可以反复求值。
#[derive(Clone, Debug, PartialEq)]
pub enum Bound {
    Or(Vec<Bound>),
    And(Vec<Bound>),
    Not(Box<Bound>),
    Cmp(CmpOp, Term, Term),
    Truth(Term),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Term {
    /// 信号与它的类型；求值时读数类型不符报错。
    Signal(String, DataType),
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    /// 枚举名，取值为这些区间之一时相等。
    Enum(String, Vec<IntRange>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Number,
    Bool,
    Text,
    Enum,
}

fn signal_kind(t: DataType) -> Option<Kind> {
    match t {
        DataType::Bool => Some(Kind::Bool),
        DataType::String | DataType::SmartString => Some(Kind::Text),
        DataType::Bytes => None,
        _ => Some(Kind::Number),
    }
}

/// 解析名字并检查类型。名字先当信号名；与带枚举的信号比较时，不是信号名的名字当枚举名。
/// 名字同时是信号名和对面信号的枚举名时报歧义。
pub fn bind(expr: &Expr, contract: &Contract) -> Result<Bound, String> {
    Ok(match expr {
        Expr::Or(items) => Bound::Or(bind_all(items, contract)?),
        Expr::And(items) => Bound::And(bind_all(items, contract)?),
        Expr::Not(inner) => Bound::Not(Box::new(bind(inner, contract)?)),
        Expr::Truth(op) => {
            let (term, kind) = bind_operand(op, None, contract)?;
            if kind != Kind::Bool {
                return Err(format!("{} 不是布尔值，需要写成比较", show(op)));
            }
            Bound::Truth(term)
        }
        Expr::Cmp(op, a, b) => {
            let (ta, ka) = bind_operand(a, Some(b), contract)?;
            let (tb, kb) = bind_operand(b, Some(a), contract)?;
            let enum_cmp = ka == Kind::Enum || kb == Kind::Enum;
            if enum_cmp && !matches!(op, CmpOp::Eq | CmpOp::Ne) {
                return Err(format!("枚举名只能用 == 或 != 比较，不能用 {op}"));
            }
            let compatible = match (ka, kb) {
                (Kind::Enum, Kind::Number) | (Kind::Number, Kind::Enum) => true,
                (x, y) => x == y && x != Kind::Enum,
            };
            if !compatible {
                return Err(format!("{} 与 {} 类型不同，不能比较", show(a), show(b)));
            }
            if ka == Kind::Bool && !matches!(op, CmpOp::Eq | CmpOp::Ne) {
                return Err(format!("布尔值只能用 == 或 != 比较，不能用 {op}"));
            }
            Bound::Cmp(*op, ta, tb)
        }
    })
}

fn bind_all(items: &[Expr], contract: &Contract) -> Result<Vec<Bound>, String> {
    items.iter().map(|e| bind(e, contract)).collect()
}

fn show(op: &Operand) -> String {
    match op {
        Operand::Name(n) => format!("「{n}」"),
        Operand::Int(n) => n.to_string(),
        Operand::Float(n) => n.to_string(),
        Operand::Str(s) => format!("'{s}'"),
        Operand::Bool(b) => b.to_string(),
    }
}

fn bind_operand(
    op: &Operand,
    other: Option<&Operand>,
    contract: &Contract,
) -> Result<(Term, Kind), String> {
    let other_enum = other.and_then(|o| match o {
        Operand::Name(n) => contract.signals.get(n).and_then(|s| s.enum_names.as_ref()),
        _ => None,
    });
    match op {
        Operand::Int(n) => Ok((Term::Int(*n), Kind::Number)),
        Operand::Float(n) => Ok((Term::Float(*n), Kind::Number)),
        Operand::Str(s) => Ok((Term::Str(s.clone()), Kind::Text)),
        Operand::Bool(b) => Ok((Term::Bool(*b), Kind::Bool)),
        Operand::Name(name) => {
            let enum_hit = other_enum.filter(|e| e.has_name(name));
            match (contract.signals.get(name), enum_hit) {
                (Some(_), Some(_)) => {
                    Err(format!("「{name}」既是信号名又是对面信号的枚举名，有歧义"))
                }
                (Some(s), None) => {
                    let kind = signal_kind(s.data_type)
                        .ok_or_else(|| format!("bytes 信号「{name}」不能用在表达式里"))?;
                    Ok((Term::Signal(name.clone(), s.data_type), kind))
                }
                (None, Some(e)) => Ok((
                    Term::Enum(name.clone(), e.ranges_of(name).collect()),
                    Kind::Enum,
                )),
                (None, None) => Err(format!("「{name}」不是信号名，也不是对面信号的枚举名")),
            }
        }
    }
}

impl Bound {
    /// 用信号当前值求值。信号没有值、读数类型与信号类型不符时返回错误。
    pub fn eval(&self, value_of: &dyn Fn(&str) -> Option<PlcValue>) -> Result<bool, String> {
        match self {
            Bound::Or(items) => {
                for e in items {
                    if e.eval(value_of)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Bound::And(items) => {
                for e in items {
                    if !e.eval(value_of)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Bound::Not(inner) => Ok(!inner.eval(value_of)?),
            Bound::Truth(term) => match resolve(term, value_of)? {
                Resolved::Bool(b) => Ok(b),
                _ => Err("不是布尔值".into()),
            },
            Bound::Cmp(op, a, b) => compare(*op, resolve(a, value_of)?, resolve(b, value_of)?),
        }
    }
}

enum Resolved {
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    Ranges(Vec<IntRange>),
}

fn resolve(term: &Term, value_of: &dyn Fn(&str) -> Option<PlcValue>) -> Result<Resolved, String> {
    Ok(match term {
        Term::Int(n) => Resolved::Int(*n),
        Term::Float(n) => Resolved::Float(*n),
        Term::Str(s) => Resolved::Text(s.clone()),
        Term::Bool(b) => Resolved::Bool(*b),
        Term::Enum(_, ranges) => Resolved::Ranges(ranges.clone()),
        Term::Signal(name, t) => {
            let v = value_of(name).ok_or_else(|| format!("信号「{name}」没有值"))?;
            match (signal_kind(*t), v) {
                (Some(Kind::Bool), PlcValue::Bool(b)) => Resolved::Bool(b),
                (Some(Kind::Text), PlcValue::Text(s)) => Resolved::Text(s),
                (Some(Kind::Number), PlcValue::Int(i)) => Resolved::Int(i),
                (Some(Kind::Number), PlcValue::Float(f))
                    if matches!(t, DataType::F32 | DataType::F64) =>
                {
                    Resolved::Float(f)
                }
                (_, v) => {
                    return Err(format!(
                        "信号「{name}」的读数 {} 与类型 {t:?} 不符",
                        v.display()
                    ))
                }
            }
        }
    })
}

fn compare(op: CmpOp, a: Resolved, b: Resolved) -> Result<bool, String> {
    use std::cmp::Ordering;
    let ord = match (a, b) {
        (Resolved::Int(x), Resolved::Ranges(r)) | (Resolved::Ranges(r), Resolved::Int(x)) => {
            let hit = r.iter().any(|r| r.contains(x));
            return Ok(if op == CmpOp::Ne { !hit } else { hit });
        }
        (Resolved::Int(x), Resolved::Int(y)) => x.cmp(&y),
        (Resolved::Int(x), Resolved::Float(y)) => {
            (x as f64).partial_cmp(&y).ok_or("NaN 无法比较")?
        }
        (Resolved::Float(x), Resolved::Int(y)) => {
            x.partial_cmp(&(y as f64)).ok_or("NaN 无法比较")?
        }
        (Resolved::Float(x), Resolved::Float(y)) => x.partial_cmp(&y).ok_or("NaN 无法比较")?,
        (Resolved::Bool(x), Resolved::Bool(y)) => x.cmp(&y),
        (Resolved::Text(x), Resolved::Text(y)) => x.cmp(&y),
        _ => return Err("两侧类型不同".into()),
    };
    Ok(match op {
        CmpOp::Eq => ord == Ordering::Equal,
        CmpOp::Ne => ord != Ordering::Equal,
        CmpOp::Lt => ord == Ordering::Less,
        CmpOp::Le => ord != Ordering::Greater,
        CmpOp::Gt => ord == Ordering::Greater,
        CmpOp::Ge => ord != Ordering::Less,
    })
}

/// 编译好的约束：原文与对照约定绑定后的表达式。
#[derive(Clone, Debug, PartialEq)]
pub struct Constraint {
    pub text: String,
    pub expr: Bound,
}

impl Constraint {
    pub fn compile(text: &str, contract: &Contract) -> Result<Self, String> {
        Ok(Self {
            text: text.to_string(),
            expr: bind(&parse(text)?, contract)?,
        })
    }

    pub fn eval(&self, value_of: &dyn Fn(&str) -> Option<PlcValue>) -> Result<bool, String> {
        self.expr.eval(value_of)
    }
}

impl Bound {
    /// 表达式引用的信号名（可能重复）。
    pub fn signals(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.collect_signals(&mut out);
        out
    }

    fn collect_signals<'a>(&'a self, out: &mut Vec<&'a str>) {
        let term = |t: &'a Term, out: &mut Vec<&'a str>| {
            if let Term::Signal(name, _) = t {
                out.push(name.as_str());
            }
        };
        match self {
            Bound::Or(items) | Bound::And(items) => {
                for b in items {
                    b.collect_signals(out);
                }
            }
            Bound::Not(inner) => inner.collect_signals(out),
            Bound::Cmp(_, a, b) => {
                term(a, out);
                term(b, out);
            }
            Bound::Truth(t) => term(t, out),
        }
    }
}
