//! Minimal S-expression reader for KiCad files.

#[derive(Debug, Clone, PartialEq)]
pub enum Sx {
    Atom(String),
    Str(String),
    List(Vec<Sx>),
}

impl Sx {
    pub fn head(&self) -> Option<&str> {
        match self {
            Sx::List(v) => match v.first() {
                Some(Sx::Atom(a)) => Some(a.as_str()),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn items(&self) -> &[Sx] {
        match self {
            Sx::List(v) => v,
            _ => &[],
        }
    }

    /// The text of an atom or string.
    pub fn text(&self) -> Option<&str> {
        match self {
            Sx::Atom(a) | Sx::Str(a) => Some(a),
            _ => None,
        }
    }

    pub fn num(&self) -> Option<f64> {
        self.text()?.parse().ok()
    }

    /// Children that are lists with this head.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Sx> + 'a {
        self.items().iter().filter(move |c| c.head() == Some(name))
    }

    pub fn find(&self, name: &str) -> Option<&Sx> {
        self.items().iter().find(|c| c.head() == Some(name))
    }

    /// The n-th argument after the head (0-based).
    pub fn arg(&self, n: usize) -> Option<&Sx> {
        self.items().get(n + 1)
    }

    pub fn arg_text(&self, n: usize) -> Option<&str> {
        self.arg(n)?.text()
    }

    pub fn arg_num(&self, n: usize) -> Option<f64> {
        self.arg(n)?.num()
    }

    /// Value of a `(name value)` child.
    pub fn val(&self, name: &str) -> Option<&str> {
        self.find(name)?.arg_text(0)
    }

    pub fn xy(&self, name: &str) -> Option<(f64, f64)> {
        let n = self.find(name)?;
        Some((n.arg_num(0)?, n.arg_num(1)?))
    }
}

pub fn parse(src: &str) -> Result<Sx, String> {
    let b = src.as_bytes();
    let mut i = 0;
    let mut stack: Vec<Vec<Sx>> = vec![vec![]];
    while i < b.len() {
        match b[i] {
            b'(' => {
                stack.push(vec![]);
                i += 1;
            }
            b')' => {
                let done = stack.pop().ok_or("unbalanced )")?;
                stack.last_mut().ok_or("unbalanced )")?.push(Sx::List(done));
                i += 1;
            }
            b'"' => {
                i += 1;
                let mut s = Vec::new();
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' && i + 1 < b.len() {
                        i += 1;
                        s.push(match b[i] {
                            b'n' => b'\n',
                            b't' => b'\t',
                            c => c,
                        });
                    } else {
                        s.push(b[i]);
                    }
                    i += 1;
                }
                i += 1;
                stack.last_mut().ok_or("bad nesting")?.push(Sx::Str(String::from_utf8_lossy(&s).into()));
            }
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                let start = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'(' && b[i] != b')' {
                    i += 1;
                }
                stack.last_mut().ok_or("bad nesting")?.push(Sx::Atom(src[start..i].to_string()));
            }
        }
    }
    let mut top = stack.pop().ok_or("empty")?;
    if !stack.is_empty() {
        return Err("unbalanced (: file is truncated".into());
    }
    top.pop().ok_or_else(|| "empty file".into())
}

pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}

// ---- building and writing ----

/// Number as KiCad writes it: up to 6 decimals, no trailing zeros.
pub fn num(v: f64) -> String {
    let mut s = format!("{:.6}", v);
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" {
        s = "0".into();
    }
    s
}

pub fn a(s: &str) -> Sx {
    Sx::Atom(s.to_string())
}
pub fn s(v: &str) -> Sx {
    Sx::Str(v.to_string())
}
pub fn n(v: f64) -> Sx {
    Sx::Atom(num(v))
}
/// `(head args...)`
pub fn l(head: &str, args: Vec<Sx>) -> Sx {
    let mut v = vec![a(head)];
    v.extend(args);
    Sx::List(v)
}
pub fn uuid() -> Sx {
    l("uuid", vec![s(&uuid::Uuid::new_v4().to_string())])
}

impl Sx {
    pub fn items_mut(&mut self) -> &mut Vec<Sx> {
        match self {
            Sx::List(v) => v,
            _ => panic!("items_mut on atom"),
        }
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut Sx> {
        self.items_mut().iter_mut().find(|c| c.head() == Some(name))
    }

    pub fn all_mut<'a>(&'a mut self, name: &'a str) -> impl Iterator<Item = &'a mut Sx> + 'a {
        self.items_mut().iter_mut().filter(move |c| c.head() == Some(name))
    }

    /// Replace (or add) the `(name ...)` child.
    pub fn set(&mut self, child: Sx) {
        let name = child.head().unwrap_or("").to_string();
        match self.find_mut(&name) {
            Some(c) => *c = child,
            None => self.items_mut().push(child),
        }
    }

    pub fn push(&mut self, child: Sx) {
        self.items_mut().push(child);
    }

    /// Set the n-th argument (0-based, after the head).
    pub fn set_arg(&mut self, n: usize, v: Sx) {
        let items = self.items_mut();
        while items.len() < n + 2 {
            items.push(a(""));
        }
        items[n + 1] = v;
    }

    /// `(property "Name" "value" ...)` child with this name.
    pub fn property(&self, name: &str) -> Option<&Sx> {
        self.all("property").find(|p| p.arg_text(0) == Some(name))
    }
    pub fn property_mut(&mut self, name: &str) -> Option<&mut Sx> {
        self.items_mut().iter_mut().find(|p| p.head() == Some("property") && p.arg_text(0) == Some(name))
    }
    pub fn prop(&self, name: &str) -> Option<&str> {
        self.property(name)?.arg_text(1)
    }

    /// Pretty-printed, KiCad style (tabs, one child list per line).
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out.push('\n');
        out
    }

    fn write(&self, out: &mut String, depth: usize) {
        match self {
            Sx::Atom(v) => out.push_str(v),
            Sx::Str(v) => out.push_str(&quote(v)),
            Sx::List(items) => {
                let simple = items.iter().all(|c| !matches!(c, Sx::List(_)))
                    || items.iter().all(|c| matches!(c, Sx::List(_)) && c.head() == Some("xy"));
                out.push('(');
                if simple {
                    for (i, c) in items.iter().enumerate() {
                        if i > 0 {
                            out.push(' ');
                        }
                        c.write(out, depth + 1);
                    }
                    out.push(')');
                    return;
                }
                let mut first_list = true;
                for (i, c) in items.iter().enumerate() {
                    match c {
                        Sx::List(_) => {
                            if c.head() == Some("xy") && !first_list {
                                out.push(' ');
                            } else {
                                out.push('\n');
                                for _ in 0..=depth {
                                    out.push('\t');
                                }
                            }
                            first_list = false;
                            c.write(out, depth + 1);
                        }
                        _ => {
                            if i > 0 {
                                out.push(' ');
                            }
                            c.write(out, depth + 1);
                        }
                    }
                }
                out.push('\n');
                for _ in 0..depth {
                    out.push('\t');
                }
                out.push(')');
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_nested() {
        let s = parse("(kicad_pcb (version 2) (net 1 \"GND\") (pad \"1\" smd (at 1.5 -2)))").unwrap();
        assert_eq!(s.head(), Some("kicad_pcb"));
        assert_eq!(s.val("version"), Some("2"));
        assert_eq!(s.find("net").unwrap().arg_text(1), Some("GND"));
        assert_eq!(s.find("pad").unwrap().xy("at"), Some((1.5, -2.0)));
    }

    #[test]
    fn round_trips() {
        let src = "(kicad_sch (version 1) (lib_symbols (symbol \"Device:R\" (pin passive line (at 0 3.81 270) (length 1.27)))) (wire (pts (xy 1 2) (xy 3 4))))";
        let a = parse(src).unwrap();
        let b = parse(&a.pretty()).unwrap();
        assert_eq!(a, b);
        assert_eq!(num(1.250000), "1.25");
        assert_eq!(num(-0.0000001), "0");
    }
}
