//! The declarative selector language a view uses to name the values it checks.
//!
//! There are two grammars, chosen by the view's format. A *tree selector* addresses the
//! map/array/scalar tree that JSON, YAML, and TOML all are; an *XML selector* addresses an element
//! tree and can end at an attribute. Both compile to a small vector of matchers that is only ever
//! *matched* against a document, never *evaluated*: there is no expression to run, no back
//! reference, and no way for a selector to name anything but a path. That is the whole safety
//! argument — a selector is data, and the worst a malformed one can do is fail to compile.

/// One step of a compiled tree selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// A map member with exactly this key.
    Key(Box<str>),

    /// Any single map key at this level (`*`).
    AnyKey,

    /// The array element at this index (`[n]`).
    Index(usize),

    /// Any array element (`[]`).
    AnyIndex,

    /// Zero or more levels of maps or arrays (`**`).
    Descend,
}

/// One step of a compiled XML selector's element path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XmlStep {
    /// An element with exactly this local name.
    Name(Box<str>),

    /// Any element at this level (`*`).
    AnyElement,

    /// Zero or more levels of elements (`//` or `**`).
    Descend,
}

/// What an XML selector ends at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XmlTarget {
    /// The direct text nodes of the addressed element.
    Text,

    /// The value of the named attribute on the addressed element.
    Attribute(Box<str>),
}

/// One step of a concrete path through a document, built as a parser walks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathStep<'a> {
    /// A map member reached by this key.
    Key(&'a str),

    /// An array element reached by this index.
    Index(usize),
}

/// A compiled selector: either a tree path or an XML path with a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selector {
    /// A JSON/YAML/TOML tree selector.
    Tree(Vec<Step>),

    /// An XML selector.
    Xml {
        /// The element path leading to the target.
        steps: Vec<XmlStep>,

        /// What the selector ends at.
        target: XmlTarget,
    },
}

impl Selector {
    /// Compiles `path` as an XML selector when `xml` is set, or as a tree selector otherwise.
    ///
    /// # Errors
    ///
    /// Returns a message naming what is wrong when the text is not a valid selector.
    pub(crate) fn compile(path: &str, xml: bool) -> Result<Self, String> {
        if xml {
            let (steps, target) = compile_xml(path)?;
            Ok(Self::Xml { steps, target })
        } else {
            Ok(Self::Tree(compile_tree(path)?))
        }
    }

    /// Whether this tree selector reaches exactly the scalar at `path`.
    pub(crate) fn matches_tree(&self, path: &[PathStep<'_>]) -> bool {
        match self {
            Self::Tree(steps) => tree_matches(steps, path),
            Self::Xml { .. } => false,
        }
    }

    /// Whether this XML selector selects the direct text of the element at `elements`.
    pub(crate) fn matches_xml_text(&self, elements: &[&str]) -> bool {
        matches!(self, Self::Xml { steps, target: XmlTarget::Text } if xml_matches(steps, elements))
    }

    /// Whether this XML selector selects `attribute` on the element at `elements`.
    pub(crate) fn matches_xml_attribute(&self, elements: &[&str], attribute: &str) -> bool {
        match self {
            Self::Xml {
                steps,
                target: XmlTarget::Attribute(name),
            } => name.as_ref() == attribute && xml_matches(steps, elements),
            Self::Tree(_) | Self::Xml { .. } => false,
        }
    }
}

/// Matches a compiled tree selector against a concrete path, both fully consumed.
fn tree_matches(steps: &[Step], path: &[PathStep<'_>]) -> bool {
    match steps.split_first() {
        None => path.is_empty(),
        Some((Step::Descend, rest)) => (0..=path.len()).any(|skip| tree_matches(rest, &path[skip..])),
        Some((step, rest)) => match path.split_first() {
            Some((head, tail)) => step_matches(step, head) && tree_matches(rest, tail),
            None => false,
        },
    }
}

/// Whether one selector step matches one path step.
fn step_matches(step: &Step, head: &PathStep<'_>) -> bool {
    match (step, head) {
        (Step::Key(key), PathStep::Key(name)) => key.as_ref() == *name,
        (Step::Index(index), PathStep::Index(at)) => index == at,
        (Step::AnyKey, PathStep::Key(_)) | (Step::AnyIndex, PathStep::Index(_)) => true,
        _ => false,
    }
}

/// Matches a compiled XML element path against a concrete element stack, both fully consumed.
fn xml_matches(steps: &[XmlStep], path: &[&str]) -> bool {
    match steps.split_first() {
        None => path.is_empty(),
        Some((XmlStep::Descend, rest)) => (0..=path.len()).any(|skip| xml_matches(rest, &path[skip..])),
        Some((XmlStep::Name(name), rest)) => match path.split_first() {
            Some((head, tail)) => name.as_ref() == *head && xml_matches(rest, tail),
            None => false,
        },
        Some((XmlStep::AnyElement, rest)) => match path.split_first() {
            Some((_head, tail)) => xml_matches(rest, tail),
            None => false,
        },
    }
}

/// Compiles a JSON/YAML/TOML tree selector.
fn compile_tree(input: &str) -> Result<Vec<Step>, String> {
    if input.is_empty() {
        return Err(String::from("the selector is empty"));
    }

    let mut steps = Vec::new();
    let mut rest = input;

    loop {
        if let Some(after) = rest.strip_prefix('[') {
            let (step, tail) = parse_bracket(after)?;
            steps.push(step);
            rest = tail;
        } else {
            let end = rest.find(['.', '[']).unwrap_or(rest.len());
            let word = rest.get(..end).ok_or_else(|| String::from("the selector is not valid text"))?;
            if word.is_empty() {
                return Err(String::from("the selector has an empty step"));
            }
            steps.push(bareword_step(word));
            rest = rest.get(end..).unwrap_or("");
        }

        if rest.is_empty() {
            break;
        }
        if rest.starts_with('[') {
            continue;
        }
        if let Some(after) = rest.strip_prefix('.') {
            if after.is_empty() {
                return Err(String::from("the selector ends with `.`"));
            }
            if after.starts_with('.') {
                return Err(String::from("the selector has an empty step"));
            }
            rest = after;
            continue;
        }

        return Err(format!("unexpected `{rest}` in the selector"));
    }

    Ok(steps)
}

/// Parses one `[...]` attachment, given the text just after the `[`.
fn parse_bracket(after: &str) -> Result<(Step, &str), String> {
    if let Some(rest) = after.strip_prefix(']') {
        return Ok((Step::AnyIndex, rest));
    }
    if let Some(rest) = after.strip_prefix('"') {
        return parse_quoted_key(rest, '"');
    }
    if let Some(rest) = after.strip_prefix('\'') {
        return parse_quoted_key(rest, '\'');
    }

    let end = after.find(']').ok_or_else(|| String::from("a `[` has no matching `]`"))?;
    let digits = after.get(..end).ok_or_else(|| String::from("the selector is not valid text"))?;
    let index = digits
        .parse::<usize>()
        .map_err(|_error| format!("`{digits}` is not an array index"))?;
    let rest = after.get(end + 1..).unwrap_or("");

    Ok((Step::Index(index), rest))
}

/// Parses a quoted key literal, given the text just after the opening quote.
fn parse_quoted_key(after: &str, quote: char) -> Result<(Step, &str), String> {
    let end = after.find(quote).ok_or_else(|| String::from("a quoted key has no closing quote"))?;
    let key = after.get(..end).ok_or_else(|| String::from("the selector is not valid text"))?;
    let remainder = after.get(end + quote.len_utf8()..).unwrap_or("");
    let rest = remainder
        .strip_prefix(']')
        .ok_or_else(|| String::from("a quoted key is not closed by `]`"))?;

    Ok((Step::Key(Box::from(key)), rest))
}

/// Turns one bareword step into `AnyKey`, `Descend`, or a literal `Key`.
fn bareword_step(word: &str) -> Step {
    match word {
        "*" => Step::AnyKey,
        "**" => Step::Descend,
        name => Step::Key(Box::from(name)),
    }
}

/// Compiles an XML selector into an element path and a target.
fn compile_xml(input: &str) -> Result<(Vec<XmlStep>, XmlTarget), String> {
    if input.is_empty() {
        return Err(String::from("the selector is empty"));
    }

    let mut steps = Vec::new();
    let mut target = XmlTarget::Text;
    let parts: Vec<&str> = input.split('/').collect();
    let last = parts.len().saturating_sub(1);

    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            push_descend(&mut steps);
            continue;
        }
        if let Some(name) = part.strip_prefix('@') {
            if index != last {
                return Err(String::from("an attribute `@name` may only be the last step"));
            }
            if name.is_empty() {
                return Err(String::from("an attribute step names no attribute"));
            }
            target = XmlTarget::Attribute(Box::from(name));
            continue;
        }

        match *part {
            "**" => push_descend(&mut steps),
            "*" => steps.push(XmlStep::AnyElement),
            name => steps.push(XmlStep::Name(Box::from(name))),
        }
    }

    Ok((steps, target))
}

/// Pushes a recursive-descent step, collapsing it into an adjacent one.
fn push_descend(steps: &mut Vec<XmlStep>) {
    if !matches!(steps.last(), Some(XmlStep::Descend)) {
        steps.push(XmlStep::Descend);
    }
}

#[cfg(test)]
mod tests {
    use super::{PathStep, Selector, Step, XmlTarget};

    fn tree(path: &str) -> Vec<Step> {
        match Selector::compile(path, false).expect("valid tree selector") {
            Selector::Tree(steps) => steps,
            Selector::Xml { .. } => panic!("expected a tree selector"),
        }
    }

    #[test]
    fn a_dotted_path_of_keys_compiles_to_key_steps() {
        assert_eq!(
            tree("info.title"),
            vec![Step::Key(Box::from("info")), Step::Key(Box::from("title"))]
        );
    }

    #[test]
    fn wildcards_indices_and_descent_each_compile() {
        assert_eq!(
            tree("paths.*.*.description"),
            vec![
                Step::Key(Box::from("paths")),
                Step::AnyKey,
                Step::AnyKey,
                Step::Key(Box::from("description")),
            ]
        );
        assert_eq!(
            tree("servers[].url"),
            vec![Step::Key(Box::from("servers")), Step::AnyIndex, Step::Key(Box::from("url"))]
        );
        assert_eq!(tree("items[2]"), vec![Step::Key(Box::from("items")), Step::Index(2)]);
        assert_eq!(tree("**.title"), vec![Step::Descend, Step::Key(Box::from("title"))]);
    }

    #[test]
    fn a_quoted_key_may_contain_delimiters() {
        assert_eq!(tree(r#"["a.b"]"#), vec![Step::Key(Box::from("a.b"))]);
        assert_eq!(tree("['a b'].c"), vec![Step::Key(Box::from("a b")), Step::Key(Box::from("c"))]);
    }

    #[test]
    fn malformed_tree_selectors_are_refused() {
        for bad in ["", ".", "a.", "a..b", "a[", "a[abc]", "a['b]", "['b'"] {
            assert!(Selector::compile(bad, false).is_err(), "`{bad}` should be refused");
        }
    }

    #[test]
    fn a_tree_selector_matches_only_a_fully_consumed_path() {
        let selector = Selector::compile("paths.*.description", false).expect("valid");
        assert!(selector.matches_tree(&[PathStep::Key("paths"), PathStep::Key("/pets"), PathStep::Key("description")]));
        assert!(!selector.matches_tree(&[PathStep::Key("paths"), PathStep::Key("/pets")]));
        assert!(!selector.matches_tree(&[PathStep::Key("paths"), PathStep::Index(0), PathStep::Key("description")]));
    }

    #[test]
    fn descent_matches_any_depth_including_zero() {
        let selector = Selector::compile("**.text", false).expect("valid");
        assert!(selector.matches_tree(&[PathStep::Key("text")]));
        assert!(selector.matches_tree(&[PathStep::Key("a"), PathStep::Index(1), PathStep::Key("text")]));
        assert!(!selector.matches_tree(&[PathStep::Key("other")]));
    }

    #[test]
    fn an_index_step_matches_only_that_index() {
        let selector = Selector::compile("items[1].text", false).expect("valid");
        assert!(selector.matches_tree(&[PathStep::Key("items"), PathStep::Index(1), PathStep::Key("text")]));
        assert!(!selector.matches_tree(&[PathStep::Key("items"), PathStep::Index(0), PathStep::Key("text")]));
    }

    #[test]
    fn an_xml_text_selector_compiles_and_matches_by_element_path() {
        let selector = Selector::compile("root/data/value", true).expect("valid xml selector");
        assert!(matches!(
            &selector,
            Selector::Xml {
                target: XmlTarget::Text,
                ..
            }
        ));
        assert!(selector.matches_xml_text(&["root", "data", "value"]));
        assert!(!selector.matches_xml_text(&["root", "value"]));
    }

    #[test]
    fn a_recursive_xml_selector_matches_any_depth() {
        let selector = Selector::compile("//value", true).expect("valid");
        assert!(selector.matches_xml_text(&["value"]));
        assert!(selector.matches_xml_text(&["a", "b", "value"]));

        let embedded = Selector::compile("a//c", true).expect("valid");
        assert!(embedded.matches_xml_text(&["a", "b", "c"]));
        assert!(embedded.matches_xml_text(&["a", "c"]));
    }

    #[test]
    fn an_xml_attribute_selector_targets_the_named_attribute() {
        let anywhere = Selector::compile("//@alt", true).expect("valid");
        assert!(anywhere.matches_xml_attribute(&["img"], "alt"));
        assert!(anywhere.matches_xml_attribute(&["a", "img"], "alt"));
        assert!(!anywhere.matches_xml_attribute(&["img"], "src"));
        assert!(!anywhere.matches_xml_text(&["img"]));

        let rooted = Selector::compile("a/@x", true).expect("valid");
        assert!(rooted.matches_xml_attribute(&["a"], "x"));
        assert!(!rooted.matches_xml_attribute(&["b", "a"], "x"));
    }

    #[test]
    fn a_star_matches_any_single_element() {
        let selector = Selector::compile("root/*/value", true).expect("valid");
        assert!(selector.matches_xml_text(&["root", "data", "value"]));
        assert!(!selector.matches_xml_text(&["root", "value"]));
    }

    #[test]
    fn malformed_xml_selectors_are_refused() {
        for bad in ["", "a/@b/c", "a/@"] {
            assert!(Selector::compile(bad, true).is_err(), "`{bad}` should be refused");
        }
    }

    #[test]
    fn a_tree_selector_never_matches_xml_queries() {
        let selector = Selector::compile("a.b", false).expect("valid");
        assert!(!selector.matches_xml_text(&["a", "b"]));
        assert!(!selector.matches_xml_attribute(&["a"], "b"));
    }
}
