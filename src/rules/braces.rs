//! Brace expansion: the words a shell makes of `pus{h,}` or `{a..c}` before it runs a command.

/// A character of a word, and whether it was given without quotes or a backslash. Only for `{`, `,`, `}`, `.` and `=`:
/// the others are `false`. [`QUOTE`] is no character of the word.
pub type Marked = (char, bool);

/// Where a quote opens: a word with one is kept when it is empty.
pub const QUOTE: Marked = ('"', true);

/// Groups nested deeper than this leave the word as it is.
const MAX_NESTED: usize = 200;

/// A part of a word, read into what each group in it can become.
enum Part {
    Char(Marked),
    /// `{a,b}`: its alternatives, and the number of words they make.
    Group(Vec<Vec<Part>>, usize),
    /// `{1..9..2}` or `{a..e}`.
    Sequence(Sequence),
}

struct Sequence {
    start: i64,
    step: i64,
    count: usize,
    letters: bool,
}

/// The words `word` expands to, in the shell's order and at most `limit`; `None` without a group. A word that is `None`
/// is empty without quotes: bash leaves it out, zsh and ksh keep it. `=git` is `/git`, as zsh puts the program's path
/// there: a path names the program, and isn't the argument `git`.
pub fn expand(word: &[Marked], limit: usize) -> Option<Vec<Option<String>>> {
    if !word.iter().any(|mark| matches!(mark, ('{' | '=', true))) {
        return None;
    }
    let parts = read(word)?;
    let words = (0..count(&parts).min(limit)).map(|at| {
        let mut word = Vec::new();
        nth(&parts, at, &mut word);
        let mut expanded = text(&word);
        if expanded.len() > 1 && word.iter().find(|mark| **mark != QUOTE) == Some(&('=', true)) {
            expanded.replace_range(..1, "/");
        }
        (!word.is_empty()).then_some(expanded)
    });
    Some(words.collect())
}

pub fn text(word: &[Marked]) -> String {
    word.iter().filter(|mark| **mark != QUOTE).map(|(c, _)| c).collect()
}

/// The parts of `word`. A brace that no other closes, or without a `,` or `..` in it, is text (`{}`, `HEAD@{1}`).
fn read(word: &[Marked]) -> Option<Vec<Part>> {
    // Of each open group, the alternatives before the one being read.
    let mut open: Vec<(Vec<Vec<Part>>, Vec<Part>)> = Vec::new();
    let mut parts = Vec::new();
    for mark in word {
        match mark {
            ('{', true) => {
                if open.len() == MAX_NESTED {
                    return None;
                }
                open.push((Vec::new(), std::mem::take(&mut parts)));
            }
            (',', true) if !open.is_empty() => open.last_mut()?.0.push(std::mem::take(&mut parts)),
            ('}', true) if !open.is_empty() => {
                let (mut alternatives, before) = open.pop()?;
                let last = std::mem::replace(&mut parts, before);
                if !alternatives.is_empty() {
                    alternatives.push(last);
                    let count = alternatives.iter().fold(0, |sum: usize, parts| sum.saturating_add(count(parts)));
                    parts.push(Part::Group(alternatives, count));
                } else if let Some(sequence) = sequence(&last) {
                    parts.push(Part::Sequence(sequence));
                } else {
                    parts.push(Part::Char(('{', false)));
                    parts.extend(last);
                    parts.push(Part::Char(('}', false)));
                }
            }
            mark => parts.push(Part::Char(*mark)),
        }
    }
    while let Some((alternatives, before)) = open.pop() {
        let last = std::mem::replace(&mut parts, before);
        parts.push(Part::Char(('{', false)));
        for alternative in alternatives {
            parts.extend(alternative);
            parts.push(Part::Char((',', false)));
        }
        parts.extend(last);
    }
    Some(parts)
}

/// What is between the braces of `{1..9}`, `{1..9..2}` or `{a..e}`.
fn sequence(parts: &[Part]) -> Option<Sequence> {
    let marks: Option<Vec<Marked>> = parts.iter().map(|part| if let Part::Char(mark) = part { Some(*mark) } else { None }).collect();
    let marks = marks.filter(|marks| marks.iter().filter(|mark| **mark == ('.', true)).count() >= 2)?;
    let text = text(&marks);
    let mut fields = text.split("..");
    let (start, end, step) = (fields.next()?, fields.next()?, fields.next());
    if fields.next().is_some() {
        return None;
    }
    let letter = |text: &str| text.parse().ok().filter(char::is_ascii_alphabetic).map(|c: char| i64::from(u32::from(c)));
    let (start, end, letters) = match (start.parse::<i64>(), end.parse::<i64>()) {
        (Ok(start), Ok(end)) => (start, end, false),
        _ => (letter(start)?, letter(end)?, true),
    };
    let step = step.map_or(Some(1), |step| step.parse::<i64>().ok())?.unsigned_abs().max(1);
    let count = usize::try_from(start.abs_diff(end) / step).unwrap_or(usize::MAX).saturating_add(1);
    let step = i64::try_from(step).unwrap_or(i64::MAX);
    Some(Sequence { start, step: if start > end { -step } else { step }, count, letters })
}

/// How many words `parts` make.
fn count(parts: &[Part]) -> usize {
    parts.iter().fold(1, |product: usize, part| product.saturating_mul(choices(part)))
}

fn choices(part: &Part) -> usize {
    match part {
        Part::Char(_) => 1,
        Part::Group(_, count) => *count,
        Part::Sequence(sequence) => sequence.count,
    }
}

/// Adds the word number `at` that `parts` make to `word`. As in a number, the last group changes fastest.
fn nth(parts: &[Part], mut at: usize, word: &mut Vec<Marked>) {
    let mut chosen: Vec<usize> = parts
        .iter()
        .rev()
        .map(|part| {
            let choices = choices(part);
            let choice = at % choices;
            at /= choices;
            choice
        })
        .collect();
    for part in parts {
        let mut choice = chosen.pop().unwrap_or_default();
        match part {
            Part::Char(mark) => word.push(*mark),
            Part::Group(alternatives, _) => {
                for alternative in alternatives {
                    let count = count(alternative);
                    if choice < count {
                        nth(alternative, choice, word);
                        break;
                    }
                    choice -= count;
                }
            }
            Part::Sequence(Sequence { start, step, letters, .. }) => {
                let value = start.saturating_add(step.saturating_mul(i64::try_from(choice).unwrap_or(i64::MAX)));
                match u32::try_from(value).ok().and_then(char::from_u32).filter(|_| *letters) {
                    Some(letter) => word.push((letter, false)),
                    None => word.extend(value.to_string().chars().map(|c| (c, false))),
                }
            }
        }
    }
}
