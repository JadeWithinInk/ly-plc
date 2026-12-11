//! 约束表达式：比较 `== != < <= > >=`、逻辑 `&& || !`、括号；操作数为信号名、枚举名、数字、
//! 字符串（单引号或双引号）、`true` / `false`。没有函数、赋值与循环。

use std::fmt;

use ly_plc::{DataType, PlcValue};

use crate::schema::{Contract, IntRange};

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
    Num(f64),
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
    Num(f64),
    Str(String),
    Op(&'static str),
    Open,
    Close,
}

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
            out.push(Token::Num(
                s.parse().map_err(|_| format!("无法识别的数字「{s}」"))?,
            ));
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
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        let op = match two.as_str() {
            "==" | "!=" | "<=" | ">=" | "&&" | "||" => Some(two.as_str()),
            _ => None,
        };
        if let Some(op) = op {
            out.push(Token::Op(match op {
                "==" => "==",
                "!=" => "!=",
                "<=" => "<=",
                ">=" => ">=",
                "&&" => "&&",
                _ => "||",
            }));
            i += 2;
            continue;
        }
        out.push(match c {
            '<' => Token::Op("<"),
            '>' => Token::Op(">"),
            '!' => Token::Op("!"),
            '-' => Token::Op("-"),
            '(' => Token::Open,
            ')' => Token::Close,
            _ => return Err(format!("无法识别的字符「{c}」")),
        });
        i += 1;
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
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
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        if self.peek() == Some(&Token::Open) {
            self.pos += 1;
            let inner = self.or()?;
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
            (Token::Num(n), neg) => Ok(Operand::Num(if neg { -n } else { n })),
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

/// 已对照约定解析过名字与类型的表达式。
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
    Signal(String),
    Num(f64),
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
        Operand::Num(n) => n.to_string(),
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
        Operand::Num(n) => Ok((Term::Num(*n), Kind::Number)),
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
                    Ok((Term::Signal(name.clone()), kind))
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
    /// 用信号当前值求值；信号没有值时返回错误。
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
    Num(f64),
    Bool(bool),
    Text(String),
    Ranges(Vec<IntRange>),
}

fn resolve(term: &Term, value_of: &dyn Fn(&str) -> Option<PlcValue>) -> Result<Resolved, String> {
    Ok(match term {
        Term::Num(n) => Resolved::Num(*n),
        Term::Str(s) => Resolved::Text(s.clone()),
        Term::Bool(b) => Resolved::Bool(*b),
        Term::Enum(_, ranges) => Resolved::Ranges(ranges.clone()),
        Term::Signal(name) => match value_of(name).ok_or_else(|| format!("信号「{name}」没有值"))?
        {
            PlcValue::Int(i) => Resolved::Num(i as f64),
            PlcValue::Float(f) => Resolved::Num(f),
            PlcValue::Bool(b) => Resolved::Bool(b),
            PlcValue::Text(s) => Resolved::Text(s),
            PlcValue::Bytes(_) => return Err(format!("信号「{name}」是原始字节")),
        },
    })
}

fn compare(op: CmpOp, a: Resolved, b: Resolved) -> Result<bool, String> {
    use std::cmp::Ordering;
    let ord = match (a, b) {
        (Resolved::Num(x), Resolved::Ranges(r)) | (Resolved::Ranges(r), Resolved::Num(x)) => {
            let hit = x.fract() == 0.0 && r.iter().any(|r| r.contains(x as i64));
            return Ok(if op == CmpOp::Ne { !hit } else { hit });
        }
        (Resolved::Num(x), Resolved::Num(y)) => x.partial_cmp(&y).ok_or("NaN 无法比较")?,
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
