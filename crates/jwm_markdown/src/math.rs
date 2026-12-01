//! A bounded inert TeX-like subset. Unknown/malformed notation falls back intact.
use super::push_escaped;
const LIMIT: usize = 4096;
pub(super) fn render(source: &str, display: bool) -> Option<String> {
    if source.len() > LIMIT {
        return None;
    }
    let mut parser = Formula {
        chars: source.chars().collect(),
        at: 0,
        rise: 0,
    };
    let body = parser.row(false, 0)?;
    Some(format!(
        "<span font_family=\"serif\" size=\"{}\">{body}</span>",
        if display { "xx-large" } else { "medium" }
    ))
}
struct Formula {
    chars: Vec<char>,
    at: usize,
    rise: i32,
}
impl Formula {
    fn row(&mut self, grouped: bool, depth: usize) -> Option<String> {
        if depth > 16 {
            return None;
        }
        let mut out = String::new();
        while let Some(&ch) = self.chars.get(self.at) {
            if ch == '}' {
                if !grouped {
                    return None;
                }
                self.at += 1;
                return Some(out);
            }
            out.push_str(&self.atom(depth)?);
            if out.len() > 64 * 1024 {
                return None;
            }
        }
        (!grouped).then_some(out)
    }
    fn argument(&mut self, depth: usize) -> Option<String> {
        while self.chars.get(self.at).is_some_and(|ch| ch.is_whitespace()) {
            self.at += 1;
        }
        self.atom(depth + 1)
    }
    fn group(&mut self, depth: usize) -> Option<String> {
        while self.chars.get(self.at).is_some_and(|ch| ch.is_whitespace()) {
            self.at += 1;
        }
        if self.chars.get(self.at) != Some(&'{') {
            return None;
        }
        self.at += 1;
        self.row(true, depth + 1)
    }
    fn atom(&mut self, depth: usize) -> Option<String> {
        if depth > 16 {
            return None;
        }
        let ch = *self.chars.get(self.at)?;
        self.at += 1;
        match ch {
            '{' => self.row(true, depth + 1),
            '^' | '_' => {
                let previous = self.rise;
                self.rise += if ch == '^' { 6000 } else { -3000 };
                let rise = self.rise;
                let body = self.argument(depth)?;
                self.rise = previous;
                Some(format!(
                    "<span rise=\"{rise}\" size=\"smaller\">{body}</span>"
                ))
            }
            '\\' => {
                let start = self.at;
                while self
                    .chars
                    .get(self.at)
                    .is_some_and(|ch| ch.is_ascii_alphabetic())
                {
                    self.at += 1;
                }
                let name: String = self.chars[start..self.at].iter().collect();
                match name.as_str() {
                    "frac" => {
                        let previous = self.rise;
                        let top_rise = previous + 6000;
                        self.rise = top_rise;
                        let top = self.group(depth)?;
                        let bottom_rise = previous - 3000;
                        self.rise = bottom_rise;
                        let bottom = self.group(depth)?;
                        self.rise = previous;
                        Some(format!(
                            "<span rise=\"{top_rise}\" size=\"smaller\">{top}</span>⁄<span rise=\"{bottom_rise}\" size=\"smaller\">{bottom}</span>"
                        ))
                    }
                    "text" | "mathrm" => {
                        while self.chars.get(self.at).is_some_and(|ch| ch.is_whitespace()) {
                            self.at += 1;
                        }
                        if self.chars.get(self.at) != Some(&'{') {
                            return None;
                        }
                        self.at += 1;
                        let start = self.at;
                        while self
                            .chars
                            .get(self.at)
                            .is_some_and(|ch| !matches!(ch, '{' | '}' | '\\'))
                        {
                            self.at += 1;
                        }
                        if self.chars.get(self.at) != Some(&'}') {
                            return None;
                        }
                        let text: String = self.chars[start..self.at].iter().collect();
                        self.at += 1;
                        let mut out = String::new();
                        push_escaped(&mut out, &text);
                        Some(out)
                    }
                    "sqrt" => Some(format!(
                        "√<span overline=\"single\">{}</span>",
                        self.group(depth)?
                    )),
                    "left" | "right" => Some(String::new()),
                    "sin" | "cos" | "tan" | "log" | "ln" | "lim" | "exp" => Some(name),
                    "" => {
                        let ch = *self.chars.get(self.at)?;
                        self.at += 1;
                        if !matches!(
                            ch,
                            '{' | '}' | '_' | '^' | '%' | '$' | ' ' | ',' | ';' | '!'
                        ) {
                            return None;
                        }
                        let mut out = String::new();
                        let value = if matches!(ch, ',' | ';' | '!') {
                            " ".to_owned()
                        } else {
                            ch.to_string()
                        };
                        push_escaped(&mut out, &value);
                        Some(out)
                    }
                    _ => symbol(&name).map(str::to_owned),
                }
            }
            '}' | '$' | '\0'..='\x08' | '\x0b'..='\x1f' => None,
            ch if ch.is_alphabetic() => {
                let mut text = String::new();
                push_escaped(&mut text, &ch.to_string());
                Some(format!("<i>{text}</i>"))
            }
            ch => {
                let mut out = String::new();
                push_escaped(&mut out, &ch.to_string());
                Some(out)
            }
        }
    }
}
fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "theta" => "θ",
        "lambda" => "λ",
        "mu" => "μ",
        "pi" => "π",
        "sigma" => "σ",
        "phi" => "φ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Sigma" => "Σ",
        "Omega" => "Ω",
        "infty" => "∞",
        "times" => "×",
        "cdot" => "·",
        "pm" => "±",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "neq" => "≠",
        "approx" => "≈",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "forall" => "∀",
        "exists" => "∃",
        "rightarrow" | "to" => "→",
        "Rightarrow" => "⇒",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "partial" => "∂",
        "nabla" => "∇",
        _ => return None,
    })
}
