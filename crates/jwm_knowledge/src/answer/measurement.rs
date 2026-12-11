//! Exact numeric comparisons with independently witnessed matching scope.

use serde::Serialize;
use std::{cmp::Ordering, ops::Range};

use super::{
    AnswerError, Claim, EvidenceContext, Generation, MAX_QUOTE_BYTES, PreparedSources,
    VerifiedPassage, decimal,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MeasurementRelation {
    LeftHigher,
    RightHigher,
    Equal,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MeasurementOperand {
    pub model: String,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MeasurementComparison {
    pub metric: String,
    pub scope: String,
    pub operands: [MeasurementOperand; 2],
    pub relation: MeasurementRelation,
    pub winner: Option<String>,
}

struct Request {
    metric: String,
    scope: Vec<String>,
    names: Option<[String; 2]>,
    lower: Option<bool>,
}

impl Request {
    fn parse(question: &str) -> Option<Self> {
        let question = question.trim().trim_end_matches('?');
        let folded = question.to_ascii_lowercase();
        let (metric, scope, names, lower) = if let Some(rest) = folded.strip_prefix("compare ") {
            let (subjects, requested) = rest.split_once(" on ")?;
            let names = model_pair(subjects, " and ")?;
            let start = question.len() - requested.len();
            let split = scope_start(requested)?;
            (
                &question[start..start + split],
                &question[start + split..],
                Some(names),
                None,
            )
        } else {
            let (metric, scope, names, lower) = winner_question(question, &folded)?;
            (metric, scope, names, Some(lower))
        };
        let metric = metric.trim();
        let keyword_count = words(metric).count();
        if !(1..=5).contains(&keyword_count)
            || !words(metric).last().is_some_and(|word| {
                [
                    "f1",
                    "accuracy",
                    "precision",
                    "recall",
                    "sensitivity",
                    "specificity",
                    "latency",
                    "throughput",
                    "perplexity",
                    "error",
                    "score",
                    "rate",
                    "duration",
                    "time",
                    "loss",
                    "auc",
                    "bleu",
                ]
                .iter()
                .any(|label| word.eq_ignore_ascii_case(label))
            })
        {
            return None;
        }
        let mut terms = scope_terms(scope);
        if folded
            .split_whitespace()
            .take_while(|word| !matches!(*word, "higher" | "lower"))
            .any(|word| word == "final")
            && !terms.iter().any(|word| word == "final")
        {
            terms.push("final".to_owned());
        }
        if terms.len() < 2 {
            return None;
        }
        Some(Self {
            metric: metric.to_owned(),
            scope: terms,
            names,
            lower,
        })
    }

    fn wants_metric(&self, label: &str) -> bool {
        same_words(label, &self.metric)
    }

    fn wants_model(&self, name: &str) -> bool {
        self.names
            .as_ref()
            .is_none_or(|names| names.iter().any(|wanted| name.eq_ignore_ascii_case(wanted)))
    }

    fn scope_matches(&self, scope: &str) -> bool {
        let actual = scope_terms(scope);
        self.scope.iter().all(|term| actual.contains(term))
            && self.scope.windows(2).all(|pair| {
                let explicit = matches!(pair[0].as_str(), "release" | "version" | "revision")
                    || pair[1] == "mode"
                    || pair == ["held-out", "test"];
                !explicit || actual.windows(2).any(|other| other == pair)
            })
    }
}

fn scope_start(text: &str) -> Option<usize> {
    [" in ", " on ", " under ", " for "]
        .iter()
        .filter_map(|marker| text.find(marker))
        .min()
}

fn model_pair(text: &str, connector: &str) -> Option<[String; 2]> {
    let (left, right) = text.trim().split_once(connector)?;
    let (left, right) = (left.trim(), right.trim());
    (left != right && [left, right].iter().all(|token| model_name(token)))
        .then(|| [left.to_owned(), right.to_owned()])
}

fn winner_question<'a>(
    question: &'a str,
    folded: &str,
) -> Option<(&'a str, &'a str, Option<[String; 2]>, bool)> {
    if !folded.starts_with("which ") {
        return None;
    }
    let (at, lower) = match (folded.find(" higher "), folded.find(" lower ")) {
        (Some(at), None) => (at, false),
        (None, Some(at)) => (at, true),
        _ => return None,
    };
    let head = &folded[..at];
    let subject = head
        .strip_suffix(" has")
        .or_else(|| head.strip_suffix(" has the"))?;
    let offset = at + if lower { 7 } else { 8 };
    let rest = &question[offset..];
    if let Some((metric, names)) = rest.split_once(',') {
        let (names, scope) = names.split_once(',')?;
        let names = model_pair(&names.to_ascii_lowercase(), " or ")?;
        return Some((metric, scope, Some(names), lower));
    }
    let names = match subject.strip_prefix("which of ") {
        Some(names) => Some(model_pair(names, " and ")?),
        None => None,
    };
    let split = scope_start(&folded[offset..])?;
    Some((&rest[..split], &rest[split..], names, lower))
}

fn model_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 32
        && text.as_bytes()[0].is_ascii_alphabetic()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
        .filter(|word| !word.is_empty())
}

fn scope_terms(text: &str) -> Vec<String> {
    words(text)
        .map(str::to_ascii_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "on" | "in"
                    | "the"
                    | "under"
                    | "for"
                    | "with"
                    | "a"
                    | "an"
                    | "and"
                    | "valid"
                    | "comparison"
                    | "stated"
                    | "identical"
                    | "conditions"
            )
        })
        .collect()
}

fn scope_key(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn same_words(left: &str, right: &str) -> bool {
    words(left)
        .map(str::to_ascii_lowercase)
        .eq(words(right).map(str::to_ascii_lowercase))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Unit {
    Scalar,
    Percent,
    Milliseconds,
    Seconds,
    Microseconds,
}

impl Unit {
    fn parse(label: &str) -> Option<Self> {
        match label.to_ascii_lowercase().as_str() {
            "dimensionless" | "unitless" => Some(Self::Scalar),
            "%" | "percent" => Some(Self::Percent),
            "ms" | "millisecond" | "milliseconds" => Some(Self::Milliseconds),
            "s" | "second" | "seconds" => Some(Self::Seconds),
            "µs" | "μs" | "us" | "microsecond" | "microseconds" => Some(Self::Microseconds),
            _ => None,
        }
    }

    fn render(self, number: &str) -> String {
        match self {
            Self::Scalar => number.to_owned(),
            Self::Percent => format!("{number}%"),
            Self::Milliseconds => format!("{number} ms"),
            Self::Seconds => format!("{number} s"),
            Self::Microseconds => format!("{number} µs"),
        }
    }
}

struct Reading<'a> {
    model: &'a str,
    number: &'a str,
    parsed: decimal::Number,
    unit: Unit,
}

fn reading<'a>(
    clause: &'a str,
    request: &Request,
    declared_unit: Option<Unit>,
) -> Option<Reading<'a>> {
    let clause = clause.trim();
    let clause = clause.strip_suffix('.').unwrap_or(clause);
    let parts = clause.split_whitespace().collect::<Vec<_>>();
    let (model, rest) = parts.split_first()?;
    if !model_name(model) || !request.wants_model(model) {
        return None;
    }
    let (metric, quantity) = if rest
        .first()
        .is_some_and(|part| part.eq_ignore_ascii_case("has"))
    {
        let at = rest
            .iter()
            .position(|part| part.eq_ignore_ascii_case("of"))?;
        (&rest[1..at], &rest[at + 1..])
    } else {
        let at = rest
            .iter()
            .position(|part| part.eq_ignore_ascii_case("is") || part.eq_ignore_ascii_case("was"))?;
        (&rest[..at], &rest[at + 1..])
    };
    if !request.wants_metric(&metric.join(" ")) {
        return None;
    }
    let (number, printed) = match quantity {
        [number, label] => (*number, Some(Unit::parse(label)?)),
        [number] => number
            .strip_suffix('%')
            .map_or((*number, None), |raw| (raw, Some(Unit::Percent))),
        _ => return None,
    };
    if declared_unit
        .zip(printed)
        .is_some_and(|(one, two)| one != two)
    {
        return None;
    }
    let parsed = decimal::parse_for_ordering(number)?;
    Some(Reading {
        model,
        number,
        parsed,
        unit: printed.or(declared_unit).unwrap_or(Unit::Scalar),
    })
}

struct Observation<'a> {
    reading: Reading<'a>,
    scope: String,
    conditions: Vec<String>,
    range: Range<usize>,
    passage: &'a VerifiedPassage,
}

fn disqualified(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    words(&lowered).any(|word| {
        matches!(
            word,
            "provisional" | "withdrawn" | "invalid" | "hypothetical" | "approximate"
        )
    }) || [
        "not directly comparable",
        "must not be used",
        "failed the validity",
        "no run-selection",
        "no run selection",
        "equally applicable",
        "unresolved runs",
    ]
    .iter()
    .any(|clause| lowered.contains(clause))
}

fn field<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    let mut fields = text.split(['\n', '.']).map(str::trim).filter_map(|part| {
        let (key, value) = part.split_once(':')?;
        (key.eq_ignore_ascii_case(label) && !value.trim().is_empty()).then_some(value.trim())
    });
    let first = fields.next()?;
    fields.next().is_none().then_some(first)
}

fn record<'a>(
    passage: &'a VerifiedPassage,
    request: &Request,
) -> Option<Result<Option<Observation<'a>>, ()>> {
    let text = passage.text();
    let (header, _) = text.split_once('\n')?;
    let benchmark = header
        .split_once(' ')
        .filter(|(word, _)| word.eq_ignore_ascii_case("benchmark"))?
        .1;
    let metric = field(text, "named metric").or_else(|| field(text, "metric"))?;
    let name = benchmark.split(',').next()?;
    let parts = scope_terms(name);
    if parts.is_empty() || !parts.iter().all(|term| request.scope.contains(term)) {
        return None;
    }
    if !request.wants_metric(metric) || disqualified(text) {
        return Some(Ok(None));
    }
    let (Some(phase), Some(split), Some(mode), Some(conditions)) = (
        field(text, "phase"),
        field(text, "split"),
        field(text, "mode"),
        field(text, "conditions"),
    ) else {
        return Some(Ok(None));
    };
    let scope = format!("{benchmark} · {phase} · {split} · {mode} mode · {conditions}");
    if scope.len() > 300
        || !request.scope_matches(&scope)
        || request.scope.iter().any(|word| word == "final")
            && !scope_terms(phase).iter().any(|word| word == "final")
    {
        return Some(Ok(None));
    }
    let Some(model) = field(text, "model role").or_else(|| field(text, "model")) else {
        return Some(Err(()));
    };
    if !request.wants_model(model) {
        return Some(Ok(None));
    }
    let candidate = || {
        let unit = Unit::parse(field(text, "unit")?)?;
        let conditions = [benchmark, phase, split, mode, conditions]
            .map(scope_key)
            .to_vec();
        let mut lines = text.lines().filter_map(|line| {
            reading(line, request, Some(unit))
                .filter(|value| value.model.eq_ignore_ascii_case(model))
                .map(|value| (line, value))
        });
        let (line, reading) = lines.next()?;
        if lines.next().is_some() {
            return None;
        }
        let range = super::quote_offset(text, line)?;
        let full = 0..range.end;
        if full.len() > MAX_QUOTE_BYTES {
            return None;
        }
        Some(Observation {
            reading,
            scope,
            conditions,
            range: full,
            passage,
        })
    };
    match candidate() {
        Some(value) => Some(Ok(Some(value))),
        None => Some(Err(())),
    }
}

fn inline_statement<'a>(sentence: &'a str, request: &Request) -> Option<(&'a str, Reading<'a>)> {
    if let Some((scope, assertion)) = sentence.split_once(',')
        && scope.split_whitespace().next().is_some_and(|part| {
            ["on", "in", "under", "for"]
                .iter()
                .any(|prefix| part.eq_ignore_ascii_case(prefix))
        })
        && let Some(reading) = reading(assertion, request, None)
    {
        return Some((scope, reading));
    }
    let folded = sentence.to_ascii_lowercase();
    let split = scope_start(&folded)?;
    let scope = sentence[split + 1..].trim_end_matches('.');
    Some((scope, reading(&sentence[..split], request, None)?))
}

fn inline<'a>(
    passage: &'a VerifiedPassage,
    request: &Request,
    observed: &mut Vec<Observation<'a>>,
) -> bool {
    let text = passage.text();
    let mut related = false;
    for range in crate::enumeration::sentences(text) {
        let sentence = &text[range.clone()];
        let Some((scope, reading)) = inline_statement(sentence, request) else {
            continue;
        };
        related = true;
        if !disqualified(text) && request.scope_matches(scope) && range.len() <= MAX_QUOTE_BYTES {
            observed.push(Observation {
                reading,
                scope: scope.trim().to_owned(),
                conditions: vec![scope_key(scope)],
                range,
                passage,
            });
        }
    }
    related
}

fn corroborates(text: &str, observation: &Observation<'_>, request: &Request) -> bool {
    let side = &observation.reading;
    if disqualified(text) {
        return false;
    }
    let agrees = |reading: Reading<'_>| {
        !reading.model.eq_ignore_ascii_case(side.model)
            || (reading.unit == side.unit
                && reading.parsed.compare(&side.parsed) == Some(Ordering::Equal))
    };
    if observation.conditions.len() > 1 {
        return text
            .lines()
            .filter_map(|line| reading(line, request, Some(side.unit)))
            .all(agrees);
    }
    crate::enumeration::sentences(text)
        .into_iter()
        .filter_map(|span| {
            let (scope, reading) = inline_statement(&text[span], request)?;
            request.scope_matches(scope).then_some((scope, reading))
        })
        .all(|(scope, reading)| {
            !reading.model.eq_ignore_ascii_case(side.model)
                || (scope_key(scope) == observation.conditions[0] && agrees(reading))
        })
}

fn same_scope(left: &Observation<'_>, right: &Observation<'_>) -> bool {
    left.reading.unit == right.reading.unit && left.conditions == right.conditions
}

pub(super) fn answer(
    sources: &PreparedSources,
    context: &EvidenceContext<'_>,
    question: &str,
) -> Result<Option<Generation<Vec<Claim>>>, AnswerError> {
    let Some(request) = Request::parse(question) else {
        return Ok(None);
    };
    let mut recognized = false;
    let mut observations = Vec::new();
    for passage in sources.display_passages() {
        if passage.location().part().table_index().is_some() {
            continue;
        }
        if let Some(candidate) = record(passage, &request) {
            recognized = true;
            match candidate {
                Ok(observation) => observations.extend(observation),
                Err(()) => return Ok(Some(Generation::InsufficientEvidence)),
            }
        } else if request.names.is_some() {
            recognized |= inline(passage, &request, &mut observations);
        }
    }
    if !recognized {
        return Ok(None);
    }
    let mut models = observations
        .iter()
        .map(|o| o.reading.model.to_ascii_lowercase())
        .collect::<Vec<_>>();
    models.sort_unstable();
    models.dedup();
    let [one, two] = models.as_slice() else {
        return Ok(Some(Generation::InsufficientEvidence));
    };
    let pair = request
        .names
        .as_ref()
        .map_or([one, two], |names| [&names[0], &names[1]]);
    let sides = pair.map(|name| {
        let mut candidates = observations
            .iter()
            .filter(|o| o.reading.model.eq_ignore_ascii_case(name));
        let first = candidates.next()?;
        candidates
            .all(|other| {
                same_scope(first, other)
                    && first.reading.parsed.compare(&other.reading.parsed) == Some(Ordering::Equal)
            })
            .then_some(first)
    });
    let [Some(left), Some(right)] = sides else {
        return Ok(Some(Generation::InsufficientEvidence));
    };
    if !same_scope(left, right) {
        return Ok(Some(Generation::InsufficientEvidence));
    }
    let build = |side: &Observation<'_>| side.passage.cite_range(side.range.clone());
    let citations = [build(left)?, build(right)?];
    for (citation, observation) in citations.iter().zip([left, right]) {
        citation.read(context.index, context.store, context.space, context.cancel)?;
        let Some(text) = context.index.read_located_prose_context(
            context.store,
            context.space,
            citation.location(),
            context.cancel,
        )?
        else {
            return Ok(Some(Generation::InsufficientEvidence));
        };
        if !corroborates(&text, observation, &request) {
            return Ok(Some(Generation::InsufficientEvidence));
        }
    }
    let Some(order) = left.reading.parsed.compare(&right.reading.parsed) else {
        return Ok(Some(Generation::InsufficientEvidence));
    };
    let relation = match order {
        Ordering::Greater => MeasurementRelation::LeftHigher,
        Ordering::Less => MeasurementRelation::RightHigher,
        Ordering::Equal => MeasurementRelation::Equal,
    };
    let winner =
        request
            .lower
            .and_then(|lower| match if lower { order.reverse() } else { order } {
                Ordering::Greater => Some(left.reading.model.to_owned()),
                Ordering::Less => Some(right.reading.model.to_owned()),
                Ordering::Equal => None,
            });
    let comparison = MeasurementComparison {
        metric: request.metric,
        scope: left.scope.clone(),
        operands: [left, right].map(|o| MeasurementOperand {
            model: o.reading.model.to_owned(),
            value: o.reading.unit.render(o.reading.number),
        }),
        relation,
        winner,
    };
    Ok(Some(Generation::Ready(vec![Claim {
        citations: citations.into(),
        focus: None,
        table_field: None,
        table_calculation: None,
        table_selection: None,
        measurement_comparison: Some(comparison),
        table_inventory: None,
    }])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_named_questions_and_requires_the_explicit_revision() {
        let q = Request::parse(
            "Which of Atlas and Birch has higher accuracy on Delta release 7 in standard mode?",
        )
        .unwrap();
        assert_eq!(q.names.as_ref().unwrap(), &["atlas", "birch"]);
        assert!(q.scope_matches("Delta release 7 in standard mode with seed 8"));
        assert!(!q.scope_matches("Delta release 6 in standard mode with seed 7"));
        assert!(!q.scope_matches("Delta release 7 in fast mode using standard hardware"));
        let compare =
            Request::parse("Compare Atlas and Birch on accuracy under the Delta test protocol.")
                .unwrap();
        assert_eq!(compare.lower, None);
        assert!(compare.wants_metric("Accuracy"));
    }

    #[test]
    fn orders_exact_values_in_prefix_and_suffix_scope_statements() {
        let request = Request::parse(
            "Which has higher accuracy, Atlas or Birch, on the held-out Delta test set in standard mode?",
        ).unwrap();
        let (first_scope, first) = inline_statement(
            "On the held-out Delta test set in standard mode, Atlas accuracy is 0.8750.",
            &request,
        )
        .unwrap();
        let (second_scope, second) = inline_statement(
            "Birch accuracy is 0.8750000000000000000000000001 on the held-out Delta test set in standard mode.",
            &request,
        ).unwrap();
        assert_eq!(scope_key(first_scope), scope_key(second_scope));
        assert_eq!(first.parsed.compare(&second.parsed), Some(Ordering::Less));
        assert_ne!(
            scope_key("Protocol with threshold 1.05"),
            scope_key("Protocol with threshold 1.50")
        );
        assert!(disqualified("The result is provisional."));
    }
}
