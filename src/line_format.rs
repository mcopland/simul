//! Templates for the text of sidebar rows, such as `{place} {model} {age}`.

use anyhow::{Result, bail};

/// Each row's text before line formats existed.
pub const DEFAULT_LINE: &str = "{place} {age}";

/// What a template can show of a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// The branch and its status markers in a repo, else the short path.
    Place,
    Branch,
    /// The git status markers alone.
    Git,
    Path,
    Agent,
    Model,
    Effort,
    Command,
    /// Time in the current state; right-aligned when it ends the template.
    Age,
}

const FIELDS: [(&str, Field); 9] = [
    ("place", Field::Place),
    ("branch", Field::Branch),
    ("git", Field::Git),
    ("path", Field::Path),
    ("agent", Field::Agent),
    ("model", Field::Model),
    ("effort", Field::Effort),
    ("command", Field::Command),
    ("age", Field::Age),
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Field(Field),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineFormat {
    parts: Vec<Part>,
}

impl LineFormat {
    /// Parses `{field}` names among literal text; `{{` and `}}` are literal braces.
    pub fn parse(template: &str) -> Result<LineFormat> {
        let mut parts = Vec::new();
        let mut text = String::new();
        let mut chars = template.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '{' if chars.peek() == Some(&'{') => {
                    chars.next();
                    text.push('{');
                }
                '}' if chars.peek() == Some(&'}') => {
                    chars.next();
                    text.push('}');
                }
                '{' => {
                    let mut name = String::new();
                    loop {
                        match chars.next() {
                            Some('}') => break,
                            Some(c) => name.push(c),
                            None => bail!("unclosed {{ in line format {template:?}"),
                        }
                    }
                    let Some(&(_, field)) = FIELDS.iter().find(|(n, _)| *n == name) else {
                        let known: Vec<&str> = FIELDS.iter().map(|(n, _)| *n).collect();
                        bail!(
                            "unknown field {{{name}}} in line format {template:?}; known fields: {}",
                            known.join(", ")
                        );
                    };
                    if !text.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut text)));
                    }
                    parts.push(Part::Field(field));
                }
                '}' => bail!("unmatched }} in line format {template:?}; write }}}} for a brace"),
                c => text.push(c),
            }
        }
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }
        Ok(LineFormat { parts })
    }

    pub fn uses(&self, field: Field) -> bool {
        self.parts.contains(&Part::Field(field))
    }

    /// The row's text, and its age apart when the template ends with `{age}`, to be
    /// right-aligned; otherwise the age, if shown, is in the text and the second is empty.
    /// A field with nothing to show takes the space before it along, so it leaves no gap.
    pub fn render(&self, value: impl Fn(Field) -> String) -> (String, String) {
        let (body, age) = match self.parts.split_last() {
            Some((Part::Field(Field::Age), rest)) => (rest, value(Field::Age)),
            _ => (self.parts.as_slice(), String::new()),
        };
        let mut out = String::new();
        for part in body {
            match part {
                Part::Text(t) => out.push_str(t),
                Part::Field(f) => {
                    let v = value(*f);
                    if v.is_empty() {
                        if out.ends_with(' ') {
                            out.pop();
                        }
                    } else {
                        out.push_str(&v);
                    }
                }
            }
        }
        (out.trim().to_owned(), age)
    }
}

/// The parsed `[sidebar]` line formats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formats {
    pub agent: LineFormat,
    pub pane: LineFormat,
}

impl Formats {
    /// Whether either row shows `field`.
    pub fn uses(&self, field: Field) -> bool {
        self.agent.uses(field) || self.pane.uses(field)
    }

    /// Whether a row shows what `git status` reads; if not, the daemon doesn't run it.
    pub fn shows_git(&self) -> bool {
        [Field::Place, Field::Branch, Field::Git]
            .into_iter()
            .any(|f| self.uses(f))
    }

    /// Whether a row shows what transcripts give; if not, the daemon doesn't read them.
    pub fn shows_model(&self) -> bool {
        self.uses(Field::Model) || self.uses(Field::Effort)
    }
}

/// `{place} {age}`, each row's text before line formats existed.
impl Default for Formats {
    fn default() -> Formats {
        let place_age = LineFormat {
            parts: vec![
                Part::Field(Field::Place),
                Part::Text(" ".into()),
                Part::Field(Field::Age),
            ],
        };
        Formats {
            agent: place_age.clone(),
            pane: place_age,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(field: Field) -> String {
        match field {
            Field::Place => "main *",
            Field::Branch => "main",
            Field::Git => "*",
            Field::Path => "/d/simul",
            Field::Agent => "claude",
            Field::Model => "Opus 5.5",
            Field::Effort => "",
            Field::Command => "zsh",
            Field::Age => "3m",
        }
        .to_owned()
    }

    fn render(template: &str) -> (String, String) {
        LineFormat::parse(template).unwrap().render(values)
    }

    #[test]
    fn a_trailing_age_is_kept_apart_for_right_alignment() {
        assert_eq!(render("{place} {age}"), ("main *".into(), "3m".into()));
        assert_eq!(
            render("{branch} {model} {age}"),
            ("main Opus 5.5".into(), "3m".into())
        );
    }

    #[test]
    fn an_age_elsewhere_is_inline() {
        assert_eq!(
            render("{age} {path}"),
            ("3m /d/simul".into(), String::new())
        );
        assert_eq!(render("{place}"), ("main *".into(), String::new()));
    }

    #[test]
    fn literal_text_is_kept() {
        assert_eq!(
            render("{agent}: {command} | {age}"),
            ("claude: zsh |".into(), "3m".into())
        );
        assert_eq!(render("{{{git}}}"), ("{*}".into(), String::new()));
    }

    #[test]
    fn an_empty_field_leaves_no_gap() {
        assert_eq!(
            render("{place} {effort} {age}"),
            ("main *".into(), "3m".into())
        );
        assert_eq!(
            render("{effort} {path}"),
            ("/d/simul".into(), String::new())
        );
    }

    #[test]
    fn every_field_name_parses() {
        for (name, field) in FIELDS {
            let f = LineFormat::parse(&format!("{{{name}}}")).unwrap();
            assert!(f.uses(field), "{name}");
        }
        let f = LineFormat::parse("{place} {age}").unwrap();
        assert!(!f.uses(Field::Model));
    }

    #[test]
    fn formats_say_whether_git_and_the_model_are_shown() {
        let formats = |agent: &str, pane: &str| Formats {
            agent: LineFormat::parse(agent).unwrap(),
            pane: LineFormat::parse(pane).unwrap(),
        };
        let d = Formats::default();
        assert!(d.shows_git() && !d.shows_model());
        let f = formats("{agent} {age}", "{path} {command}");
        assert!(!f.shows_git() && !f.shows_model());
        for git in ["{place}", "{branch}", "{git}"] {
            assert!(formats("{agent}", git).shows_git(), "{git}");
        }
        assert!(formats("{effort}", "{path}").shows_model());
        assert!(formats("{model}", "{path}").shows_model());
    }

    #[test]
    fn bad_templates_say_what_is_wrong() {
        let err = |t: &str| format!("{:#}", LineFormat::parse(t).unwrap_err());
        let unknown = err("{place} {modle}");
        assert!(unknown.contains("modle"), "{unknown}");
        assert!(
            unknown.contains("model"),
            "lists the known fields: {unknown}"
        );
        assert!(err("{place").contains("unclosed"), "{}", err("{place"));
        assert!(
            err("{place} {place").contains("unclosed"),
            "{}",
            err("{place} {place")
        );
        assert!(err("place}").contains("unmatched"), "{}", err("place}"));
    }
}
