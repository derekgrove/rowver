//! Parser for recipe expressions into an AST.
//!
//! Operators and precedence follow Python from lowest to highest: `or`, `and`, `not`,
//! comparisons and `in`, `+ -`, `* / %`, unary `-`, `**`, then `sample.name`, `[mask]`, and calls.

use crate::array::{Constant, Operator};
use crate::{problem, Result};

/// One AST node of a parsed recipe expression.
#[derive(Clone, Debug, PartialEq)]
pub enum Expression {
    Constant(Constant),
    /// A branch name or a `[define]` alias.
    Name(String),
    /// `sample.name`: a field from sample metadata.
    Sample(String),
    Call(String, Vec<Expression>),
    Negate(Box<Expression>),
    Not(Box<Expression>),
    Binary(Operator, Box<Expression>, Box<Expression>),
    /// `values[mask]`: filter elements of a jagged list using a boolean mask.
    Pick(Box<Expression>, Box<Expression>),
    /// `value in [a, b]`.
    In(Box<Expression>, Vec<Expression>),
}

impl Expression {
    /// Iterate over direct child expressions in source order.
    pub(crate) fn children(&self) -> impl Iterator<Item = &Expression> {
        let (one, two, rest): (Option<&Expression>, Option<&Expression>, &[Expression]) = match self
        {
            Expression::Constant(_) | Expression::Name(_) | Expression::Sample(_) => {
                (None, None, &[])
            }
            Expression::Call(_, arguments) => (None, None, arguments),
            Expression::Negate(inner) | Expression::Not(inner) => (Some(inner), None, &[]),
            Expression::Binary(_, left, right) | Expression::Pick(left, right) => {
                (Some(left), Some(right), &[])
            }
            Expression::In(left, list) => (Some(left), None, list),
        };
        one.into_iter().chain(two).chain(rest)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(Constant),
    Text(String),
    Name(String),
    Symbol(&'static str),
}

const SYMBOLS: [&str; 18] = [
    "**", "<=", ">=", "==", "!=", "+", "-", "*", "/", "%", "<", ">", "(", ")", "[", "]", ",", ".",
];

/// Split the text into tokens, each with the column it starts at.
fn tokens(text: &str) -> Result<Vec<(Token, usize)>> {
    let characters: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < characters.len() {
        let start = at;
        let character = characters[at];
        if character.is_whitespace() {
            at += 1;
        } else if character.is_ascii_digit()
            || (character == '.' && characters.get(at + 1).is_some_and(char::is_ascii_digit))
        {
            let mut float = false;
            while at < characters.len() {
                let next = characters[at];
                let exponent = matches!(next, 'e' | 'E')
                    && characters
                        .get(at + 1)
                        .is_some_and(|after| after.is_ascii_digit() || matches!(after, '+' | '-'));
                if exponent {
                    float = true;
                    at += 2;
                } else if next == '.' {
                    float = true;
                    at += 1;
                } else if next.is_ascii_digit() || next == '_' {
                    at += 1;
                } else {
                    break;
                }
            }
            let written: String = characters[start..at]
                .iter()
                .filter(|c| **c != '_')
                .collect();
            let number = match float {
                true => written.parse().map(Constant::Float).map_err(|_| problem(format!("{written} is not a number (column {})", start + 1))),
                false => written.parse().map(Constant::Whole).map_err(|_| problem(format!("{written} is more than the largest whole number, {} (column {}): write it as a float, as {written}.0", i64::MAX, start + 1))),
            }?;
            out.push((Token::Number(number), start));
        } else if character.is_alphabetic() || character == '_' {
            while at < characters.len()
                && (characters[at].is_alphanumeric() || characters[at] == '_')
            {
                at += 1;
            }
            out.push((Token::Name(characters[start..at].iter().collect()), start));
        } else if character == '"' || character == '\'' {
            at += 1;
            while at < characters.len() && characters[at] != character {
                at += 1;
            }
            if at == characters.len() {
                return Err(problem(format!(
                    "The text starting at column {} is never closed",
                    start + 1
                )));
            }
            out.push((
                Token::Text(characters[start + 1..at].iter().collect()),
                start,
            ));
            at += 1;
        } else {
            let rest: String = characters[at..].iter().take(2).collect();
            let Some(symbol) = SYMBOLS.iter().find(|symbol| rest.starts_with(**symbol)) else {
                let doubled = rest.len() == 2
                    && rest.chars().all(|c| c == character)
                    && "&|".contains(character);
                let found = if doubled {
                    rest.as_str()
                } else {
                    &rest[..character.len_utf8()]
                };
                let write = match character {
                    '=' => ": to compare, write ==, as x == 1",
                    '!' => ": write not, as not x",
                    '&' => ": write and, as a and b",
                    '|' => ": write or, as a or b",
                    _ => "",
                };
                return Err(problem(format!(
                    "Unexpected {found} at column {}{write}",
                    start + 1
                )));
            };
            out.push((Token::Symbol(symbol), start));
            at += symbol.len();
        }
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: Vec<(Token, usize)>,
    at: usize,
    length: usize,
    /// Current nesting depth (parentheses, calls, masks, lists, `not`, unary `-`, `**`).
    nested: usize,
    /// Depth lookup for bare identifiers (`[define]` aliases expand to their definition depth; branches have depth 1).
    named: &'a dyn Fn(&str) -> usize,
}

/// Maximum allowed expression nesting depth (see the README's "How deep" section).
pub const DEEPEST: usize = 100;

/// Parsed expression paired with its nesting depth.
type Parsed = (Expression, usize);

impl Parser<'_> {
    /// Peek at the next token without consuming it.
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at).map(|(token, _)| token)
    }

    /// Format the current token location for error messages.
    fn place(&self) -> String {
        match self.tokens.get(self.at) {
            Some((_, column)) => format!("column {}", column + 1),
            None => format!("the end (column {})", self.length + 1),
        }
    }

    /// Consume the next token if it matches `symbol`.
    fn symbol(&mut self, symbol: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Symbol(next)) if *next == symbol);
        self.at += found as usize;
        found
    }

    /// Consume the next token if it matches keyword `word`.
    fn word(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Name(next)) if next == word);
        self.at += found as usize;
        found
    }

    /// Consume `symbol` or return a syntax error.
    fn expect(&mut self, symbol: &str) -> Result<()> {
        if self.symbol(symbol) {
            Ok(())
        } else {
            Err(problem(format!("Expected {symbol} at {}", self.place())))
        }
    }

    /// Increment `inner` depth by 1, rejecting expressions that exceed [`DEEPEST`].
    fn level(&self, inner: usize) -> Result<usize> {
        if inner < DEEPEST {
            Ok(inner + 1)
        } else {
            Err(self.too_deep())
        }
    }

    /// Build a depth-limit error at the current parser position.
    fn too_deep(&self) -> crate::Error {
        problem(format!("The expression is more than {DEEPEST} levels deep at {} (a defined name as deep as its own expression): write it with fewer", self.place()))
    }

    /// Invoke `read` at `nested + 1`, rejecting before recursing past [`DEEPEST`].
    fn inside(&mut self, read: fn(&mut Self) -> Result<Parsed>) -> Result<Parsed> {
        if self.nested + 1 >= DEEPEST {
            return Err(self.too_deep());
        }
        self.nested += 1;
        let parsed = read(self);
        self.nested -= 1;
        parsed
    }

    /// Build a targeted error for unsupported dotted access `left.<dotted>` (method call or dotted branch name).
    // Kept out of `postfix` so error formatting does not inflate the recursive stack frame.
    #[inline(never)]
    fn dotted_name(&self, left: &str, at: &str) -> crate::Error {
        let dotted = self.dotted();
        let after = self.at + 2 * dotted.split('.').count() - 1;
        if matches!(self.tokens.get(after), Some((Token::Symbol("("), _))) {
            let function = dotted.rsplit('.').next().unwrap_or_default();
            return problem(format!("Only `sample` supports dotted field access, as in `sample.era` (at {at}): call functions directly with their arguments inside parentheses, e.g. `{function}(…)`, not `{left}.{dotted}(…)`"));
        }
        problem(format!("Only `sample` supports dotted field access, as in `sample.era` (at {at}): name a branch in full (e.g. `Jet_pt`) and select elements with a mask (`Jet_pt[good_jet]`); if a branch name contains a dot, write `branch('{left}.{dotted}')`"))
    }

    /// Collect the dotted identifier sequence starting at `self.at` (e.g., `obj.m_state.fPt`).
    fn dotted(&self) -> String {
        let mut parts = Vec::new();
        let mut at = self.at;
        while let Some((Token::Name(part), _)) = self.tokens.get(at) {
            parts.push(part.as_str());
            match self.tokens.get(at + 1) {
                Some((Token::Symbol("."), _)) => at += 2,
                _ => break,
            }
        }
        parts.join(".")
    }

    /// Parse a left-associative binary operator chain.
    fn chain(
        &mut self,
        next: fn(&mut Self) -> Result<Parsed>,
        operator: fn(&mut Self) -> Option<Operator>,
    ) -> Result<Parsed> {
        let (mut left, mut depth) = next(self)?;
        while let Some(found) = operator(self) {
            let (right, deep) = next(self)?;
            depth = self.level(depth.max(deep))?;
            left = Expression::Binary(found, Box::new(left), Box::new(right));
        }
        Ok((left, depth))
    }

    /// Parse `and-expression (or and-expression)*`.
    fn expression(&mut self) -> Result<Parsed> {
        self.chain(Self::both, |parser| {
            parser.word("or").then_some(Operator::Or)
        })
    }

    /// Parse `not-expression (and not-expression)*`.
    fn both(&mut self) -> Result<Parsed> {
        self.chain(Self::negation, |parser| {
            parser.word("and").then_some(Operator::And)
        })
    }

    /// Parse `not not-expression` or a comparison.
    fn negation(&mut self) -> Result<Parsed> {
        if self.word("not") {
            let (inner, depth) = self.inside(Self::negation)?;
            return Ok((Expression::Not(Box::new(inner)), self.level(depth)?));
        }
        self.comparison()
    }

    /// Parse comma-separated expressions terminated by `close`, returning them and the max depth.
    fn members(&mut self, close: &str) -> Result<(Vec<Expression>, usize)> {
        let (mut members, mut depth) = (Vec::new(), 0);
        while !self.symbol(close) {
            let (member, deep) = self.inside(Self::expression)?;
            members.push(member);
            depth = depth.max(deep);
            if !self.symbol(",") {
                self.expect(close)?;
                break;
            }
        }
        Ok((members, depth))
    }

    /// `sum [comparison sum]`, or `sum in [list]`.
    fn comparison(&mut self) -> Result<Parsed> {
        let (left, depth) = self.sum()?;
        if self.word("in") {
            self.expect("[")?;
            let (members, deep) = self.members("]")?;
            return Ok((
                Expression::In(Box::new(left), members),
                self.level(depth.max(deep))?,
            ));
        }
        let pairs = [
            ("<=", Operator::LessEqual),
            (">=", Operator::GreaterEqual),
            ("==", Operator::Equal),
            ("!=", Operator::NotEqual),
            ("<", Operator::Less),
            (">", Operator::Greater),
        ];
        for (symbol, operator) in pairs {
            if self.symbol(symbol) {
                let (right, deep) = self.sum()?;
                if pairs.iter().any(
                    |(next, _)| matches!(self.peek(), Some(Token::Symbol(found)) if found == next),
                ) {
                    return Err(problem(format!("Comparisons do not chain (the second at {}): write a < b and b < c, not a < b < c", self.place())));
                }
                let compared = Expression::Binary(operator, Box::new(left), Box::new(right));
                return Ok((compared, self.level(depth.max(deep))?));
            }
        }
        Ok((left, depth))
    }

    /// `term ((+|-) term)*`.
    fn sum(&mut self) -> Result<Parsed> {
        self.chain(Self::term, |parser| match parser.symbol("+") {
            true => Some(Operator::Add),
            false => parser.symbol("-").then_some(Operator::Subtract),
        })
    }

    /// `unary ((*|/|%) unary)*`.
    fn term(&mut self) -> Result<Parsed> {
        self.chain(Self::unary, |parser| {
            if parser.symbol("*") {
                Some(Operator::Multiply)
            } else if parser.symbol("/") {
                Some(Operator::Divide)
            } else {
                parser.symbol("%").then_some(Operator::Remainder)
            }
        })
    }

    /// `- unary`, or a power.
    fn unary(&mut self) -> Result<Parsed> {
        if self.symbol("-") {
            let (inner, depth) = self.inside(Self::unary)?;
            return Ok((Expression::Negate(Box::new(inner)), self.level(depth)?));
        }
        let (base, depth) = self.postfix()?;
        if self.symbol("**") {
            let (power, deep) = self.inside(Self::unary)?;
            let raised = Expression::Binary(Operator::Power, Box::new(base), Box::new(power));
            return Ok((raised, self.level(depth.max(deep))?));
        }
        Ok((base, depth))
    }

    /// A primary followed by any number of `[mask]`, or `sample.name`.
    fn postfix(&mut self) -> Result<Parsed> {
        let (mut value, mut depth) = self.primary()?;
        loop {
            let dot = self.place();
            if self.symbol(".") {
                let field = match (&value, self.tokens.get(self.at)) {
                    (Expression::Name(sample), Some((Token::Name(field), _))) if sample == "sample" => field.clone(),
                    (Expression::Name(sample), _) if sample == "sample" => {
                        return Err(problem(format!("Expected a name after sample. at {}", self.place())))
                    }
                    (Expression::Name(left), Some((Token::Name(_), _))) => return Err(self.dotted_name(left, &dot)),
                    _ => return Err(problem(format!("Only `sample` supports dotted field access, as in `sample.era` (at {dot}): use a full branch name such as `Muon_pt`"))),
                };
                value = Expression::Sample(field);
                self.at += 1;
            } else if self.symbol("[") {
                let (mask, deep) = self.inside(Self::expression)?;
                self.expect("]")?;
                value = Expression::Pick(Box::new(value), Box::new(mask));
                depth = self.level(depth.max(deep))?;
            } else {
                return Ok((value, depth));
            }
        }
    }

    /// A number, text, name, call, or parenthesised expression.
    fn primary(&mut self) -> Result<Parsed> {
        let place = self.place();
        let token = self.tokens.get(self.at).map(|(token, _)| token.clone());
        self.at += 1;
        let value = match token {
            Some(Token::Number(number)) => Expression::Constant(number),
            Some(Token::Text(text)) => Expression::Constant(Constant::Text(text)),
            Some(Token::Symbol("(")) => {
                let (inner, depth) = self.inside(Self::expression)?;
                self.expect(")")?;
                return Ok((inner, self.level(depth)?));
            }
            Some(Token::Name(name)) => match name.as_str() {
                "true" => Expression::Constant(Constant::Truth(true)),
                "false" => Expression::Constant(Constant::Truth(false)),
                "pi" => Expression::Constant(Constant::Float(std::f64::consts::PI)),
                "inf" => Expression::Constant(Constant::Float(f64::INFINITY)),
                "not" => return Err(problem(format!("Unexpected not at {place}: `not` applies at the start of its operand, never directly after an operator: write a == (not b)"))),
                "and" | "or" | "in" => return Err(problem(format!("Unexpected {name} at {place}"))),
                _ if self.symbol("(") => {
                    let (arguments, depth) = self.members(")")?;
                    return Ok((Expression::Call(name, arguments), self.level(depth)?));
                }
                _ => {
                    let depth = (self.named)(&name);
                    return Ok((Expression::Name(name), self.level(depth.max(1) - 1)?));
                }
            },
            Some(Token::Symbol("+")) => return Err(problem(format!("Unexpected + at {place}: there is no unary +, so write the value alone, as x"))),
            _ => return Err(problem(format!("Expected a value at {place}"))),
        };
        Ok((value, 1))
    }
}

/// Parse a single expression, rejecting any trailing tokens.
pub fn parse(text: &str) -> Result<Expression> {
    parsed(text, &|_| 1).map(|(expression, _)| expression)
}

/// Parse an expression and compute its total nesting depth using `named` for identifier depths.
pub(crate) fn parsed(text: &str, named: &dyn Fn(&str) -> usize) -> Result<Parsed> {
    let mut parser = Parser {
        tokens: tokens(text)?,
        at: 0,
        length: text.chars().count(),
        nested: 0,
        named,
    };
    let parsed = parser.expression()?;
    if parser.at < parser.tokens.len() {
        return Err(problem(format!("Unexpected text at {}", parser.place())));
    }
    Ok(parsed)
}
