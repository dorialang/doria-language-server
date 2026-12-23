//! Documentation comments as authored source writes them.

use std::collections::HashMap;

use doriac::ast::{ClassMember, DocComment, FunctionDecl, FunctionLinkage, Item, Program};
use doriac::source::Span;

/// The sections of one documentation comment. A tag begins a line and its
/// section runs to the next tag or the end of the comment, as the compiler
/// reads `@safety`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SourceDocumentation {
    narrative: String,
    safety: Option<String>,
    parameters: Vec<String>,
    returns: Vec<String>,
    throws: Vec<String>,
    tags: Vec<String>,
}

impl SourceDocumentation {
    /// The comment that ends immediately before `declaration_start`.
    pub(super) fn before(text: &str, declaration_start: usize) -> Self {
        Self::comment_before(text, declaration_start)
            .map(Self::parse)
            .unwrap_or_default()
    }

    /// The comment `program` attaches to a declaration, in `text`.
    pub(super) fn of(text: &str, comment: &DocComment) -> Self {
        text.get(comment.span.start..comment.span.end)
            .and_then(|comment| comment.strip_prefix("/**")?.strip_suffix("*/"))
            .map(Self::parse)
            .unwrap_or_default()
    }

    fn comment_before(text: &str, declaration_start: usize) -> Option<&str> {
        let prefix = text.get(..declaration_start)?.trim_end();
        let body_end = prefix.strip_suffix("*/")?.len();
        let start = prefix[..body_end].rfind("/*")?;
        prefix.get(start..body_end)?.strip_prefix("/**")
    }

    fn parse(comment: &str) -> Self {
        let mut documentation = Self::default();
        let mut narrative = Vec::new();
        let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
        for line in comment.lines() {
            let line = line.trim();
            let line = line.strip_prefix('*').unwrap_or(line).trim();
            if let Some(tagged) = line.strip_prefix('@') {
                let (tag, text) = tagged
                    .split_once(char::is_whitespace)
                    .unwrap_or((tagged, ""));
                sections.push((tag, vec![text.trim()]));
            } else if let Some((_, lines)) = sections.last_mut() {
                lines.push(line);
            } else {
                narrative.push(line);
            }
        }
        documentation.narrative = narrative.join("\n").trim().to_string();
        for (tag, lines) in sections {
            if tag == "safety" {
                let text = lines.join("\n").trim().to_string();
                if !text.is_empty() && documentation.safety.is_none() {
                    documentation.safety = Some(text);
                }
                continue;
            }
            let text = lines
                .into_iter()
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            match tag {
                "param" if !text.is_empty() => {
                    documentation.parameters.push(tag_entry(&text, 2));
                }
                "return" if !text.is_empty() => documentation.returns.push(tag_entry(&text, 1)),
                "throws" if !text.is_empty() => documentation.throws.push(tag_entry(&text, 1)),
                _ => documentation
                    .tags
                    .push(format!("`{}`", format!("@{tag} {text}").trim_end())),
            }
        }
        documentation
    }

    /// Replaces the comment's own Safety text with `safety`, which also holds
    /// what an enclosing extern block states for its declarations.
    pub(super) fn with_safety(mut self, safety: Option<&str>) -> Self {
        if let Some(safety) = safety {
            self.safety = Some(safety.to_string());
        }
        self
    }

    pub(super) fn markdown(&self) -> Option<String> {
        let mut sections = Vec::new();
        if !self.narrative.is_empty() {
            sections.push(self.narrative.clone());
        }
        sections.extend(self.safety.as_deref().map(safety_section));
        for (title, entries) in [
            ("Parameters", &self.parameters),
            ("Returns", &self.returns),
            ("Throws", &self.throws),
            ("Tags", &self.tags),
        ] {
            if !entries.is_empty() {
                sections.push(format!("**{title}**\n\n{}", entries.join("\n")));
            }
        }
        (!sections.is_empty()).then(|| sections.join("\n\n"))
    }
}

fn tag_entry(value: &str, code_parts: usize) -> String {
    let parts = value.split_whitespace().collect::<Vec<_>>();
    let (code, description) = parts.split_at(code_parts.min(parts.len()));
    let code = code.join(" ");
    if description.is_empty() {
        format!("- `{code}`")
    } else {
        format!("- `{code}`: {}", description.join(" "))
    }
}

/// The Safety section shown on a declaration and at each call of it.
pub(super) fn safety_section(text: &str) -> String {
    format!("**Safety**\n\n{text}")
}

/// What each callable of a compilation states about its callers'
/// obligations, by the authored span of its declaration. A declaration in an
/// `extern "C"` block also carries the obligations the block's comment
/// states for all of its declarations.
#[derive(Debug, Clone, Default)]
pub(super) struct SafetySections(HashMap<Span, String>);

impl SafetySections {
    pub(super) fn add_program(&mut self, program: &Program) {
        let blocks = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::ExternBlock(block) => {
                    let safety = block.documentation.as_ref()?.safety.as_ref()?;
                    Some((block.span, safety.text.as_str()))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        for item in &program.items {
            match item {
                Item::Function(function) => {
                    let shared = match function.linkage {
                        FunctionLinkage::Foreign { block } => blocks.get(&block).copied(),
                        _ => None,
                    };
                    self.add_function(function, shared);
                }
                Item::Class(class) => self.add_members(&class.members),
                Item::Trait(declaration) => self.add_members(&declaration.members),
                Item::Interface(interface) => {
                    for requirement in &interface.requirements {
                        self.add_function(requirement, None);
                    }
                }
                _ => {}
            }
        }
    }

    fn add_members(&mut self, members: &[ClassMember]) {
        for member in members {
            if let ClassMember::Method(method) = member {
                self.add_function(method, None);
            }
        }
    }

    fn add_function(&mut self, function: &FunctionDecl, shared: Option<&str>) {
        let own = function
            .documentation
            .as_ref()
            .and_then(|documentation| documentation.safety.as_ref())
            .map(|safety| safety.text.as_str());
        let text = own
            .into_iter()
            .chain(shared)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !text.is_empty() {
            self.0.insert(function.span.authored(), text);
        }
    }

    pub(super) fn get(&self, declaration: Span) -> Option<&str> {
        self.0.get(&declaration.authored()).map(String::as_str)
    }
}
