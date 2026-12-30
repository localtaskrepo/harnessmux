//! What a line hands to PowerShell or `cmd`: the script among the arguments, rewritten so that [`super::Shell`], which
//! reads as a POSIX shell, splits it into the commands PowerShell or `cmd` would run.

/// The name of PowerShell 6 and later. Its first argument that is no option is a script file.
pub(super) const PWSH: &str = "pwsh";
/// The name of Windows PowerShell. Its first argument that is no option starts a command.
pub(super) const POWERSHELL: &str = "powershell";
pub(super) const CMD: &str = "cmd";
pub(super) const SHELLS: &[&str] = &[PWSH, POWERSHELL, CMD];
/// The .NET methods that start a program, in lower case. The last needs `using namespace System.Diagnostics`.
const PROCESS_START: &[&str] = &["[system.diagnostics.process]::start", "[diagnostics.process]::start", "[process]::start"];
/// PowerShell's `eval`.
pub(super) const INVOKE_EXPRESSION: &[&str] = &["iex", "invoke-expression"];

/// PowerShell's keywords that run the pipeline after them.
const BEFORE_PIPELINE: &[&str] = &["return", "throw", "exit"];

/// What parentheses follow only as a value to test, not as a command's argument: the keywords before a condition that
/// [`super::RESERVED`] has too, and the operator `!`, as [`push_char`] writes it.
const BEFORE_CONDITION: &[&str] = &["if", "while", "until", "'!'"];

/// The operators that test whether a list holds a value, which make one boolean of the list. A `c` or `i` after the `-`
/// says whether case counts.
const MEMBERSHIP: &[&str] = &["contains", "notcontains", "in", "notin"];

/// PowerShell's options that take the next word as their value, each with the shortest form PowerShell accepts. Those
/// that hold a command or a file are in [`powershell_script`].
const POWERSHELL_VALUES: &[(&str, &str)] = &[
    ("configurationfile", "configurationfile"),
    ("configurationname", "config"),
    ("custompipename", "cus"),
    ("encodedarguments", "encodeda"),
    ("ea", "ea"),
    ("executionpolicy", "ex"),
    ("ep", "ep"),
    ("inputformat", "inp"),
    ("if", "if"),
    ("outputformat", "o"),
    ("of", "of"),
    ("psconsolefile", "p"),
    ("settingsfile", "settings"),
    ("version", "v"),
    ("windowstyle", "w"),
    ("workingdirectory", "wo"),
    ("wd", "wd"),
];
/// Its options without a value.
const POWERSHELL_FLAGS: &[(&str, &str)] = &[
    ("interactive", "i"),
    ("login", "l"),
    ("mta", "mta"),
    ("noexit", "noe"),
    ("nologo", "nol"),
    ("noninteractive", "noni"),
    ("noprofile", "nop"),
    ("noprofileloadtime", "noprofileloadtime"),
    ("sta", "sta"),
];

/// Whether `key` is one of `options` (name, shortest form), in any case.
fn is_option(key: &str, options: &[(&str, &str)]) -> bool {
    let key = key.to_ascii_lowercase();
    options.iter().any(|(name, shortest)| key.len() >= shortest.len() && name.starts_with(&key))
}

/// The script PowerShell runs for `args`, as a POSIX shell reads it: all words after `-Command`, the first one after
/// `-CommandWithArgs`, or the decoded one after `-EncodedCommand`. `None` with a script file. `bare_command`: words
/// without an option before them are a command ([`POWERSHELL`]), not a file.
pub(super) fn powershell_script(mut args: &[String], bare_command: bool) -> Option<String> {
    while let Some((word, rest)) = args.split_first() {
        let key = word.strip_prefix("--").or_else(|| word.strip_prefix(['-', '/', '–', '—', '―']));
        let is = |options| key.is_some_and(|key| is_option(key, options));
        if is(&[("command", "c")]) {
            return Some(from_powershell(&rest.join(" ")));
        } else if is(&[("commandwithargs", "commandwithargs"), ("cwa", "cwa")]) {
            return rest.first().map(|script| from_powershell(script));
        } else if is(&[("encodedcommand", "e"), ("ec", "ec")]) {
            return rest.first().map(|script| from_powershell(&decoded(script)));
        } else if is(POWERSHELL_VALUES) {
            args = rest.get(1..)?;
        } else if is(POWERSHELL_FLAGS) {
            args = rest;
        } else {
            let file = is(&[("file", "f")]) || !bare_command;
            return (!file).then(|| from_powershell(&args.join(" ")));
        }
    }
    None
}

/// The script `Invoke-Expression` runs, as a POSIX shell reads it; its `-Command` may be named.
pub(super) fn expression(args: &[String]) -> String {
    let named = |word: &str| word.strip_prefix('-').is_some_and(|key| is_option(key, &[("command", "c")]));
    from_powershell(&args.iter().filter(|word| !named(word)).map(String::as_str).collect::<Vec<_>>().join(" "))
}

/// The text of `-EncodedCommand`: UTF-16LE in base64.
fn decoded(base64: &str) -> String {
    let (mut bytes, mut bits, mut count) = (Vec::new(), 0u32, 0);
    for c in base64.bytes() {
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        bits = (bits << 6) | u32::from(digit);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count).to_le_bytes()[0]);
        }
    }
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    String::from_utf16_lossy(&units)
}

/// The scripts `cmd` may run for `args`, as a POSIX shell reads them: what follows `/c` or `/k`, also in the same word
/// (`/d/c`, `/cdir`) and with Git Bash's two slashes (`//c`).
pub(super) fn cmd_scripts(args: &[String]) -> Vec<String> {
    let switch = |word: &String| {
        let after =
            word.starts_with('/').then(|| word.to_ascii_lowercase()).and_then(|word| ["/c", "/k"].iter().filter_map(|switch| word.find(switch)).min())?;
        Some(word[after + 2..].to_owned())
    };
    let Some((at, own)) = args.iter().enumerate().find_map(|(at, word)| Some((at, switch(word)?))) else { return Vec::new() };
    let words: Vec<String> = Some(own).filter(|own| !own.is_empty()).into_iter().chain(args[at + 1..].iter().cloned()).collect();
    let line = words.join(" ");
    let mut scripts = vec![from_cmd(&line)];
    // Of a text in quotes `cmd` drops the first and the last quote, unless they hold only a program's path.
    if let Some((text, rest)) = line.trim().strip_prefix('"').and_then(|text| text.rsplit_once('"')) {
        scripts.push(from_cmd(&format!("{text}{rest}")));
    }
    // A word with a space got its quotes back when the command line was put together (`git -C "C:\my repo" push`).
    if words.len() > 1 && words.iter().any(|word| word.contains(' ')) {
        let quoted = |word: &String| if word.contains(' ') { format!("\"{word}\"") } else { word.clone() };
        scripts.push(from_cmd(&words.iter().map(quoted).collect::<Vec<_>>().join(" ")));
    }
    scripts
}

/// Adds `text` to a POSIX script as plain text of the current word.
fn push_text(script: &mut String, text: &str) {
    if !text.is_empty() && text.chars().all(char::is_alphanumeric) {
        script.push_str(text);
    } else {
        script.extend(["'", &text.replace('\'', r"'\''"), "'"]);
    }
}

fn push_char(script: &mut String, c: char) {
    push_text(script, c.encode_utf8(&mut [0; 4]));
}

/// Adds a part of a command line to a POSIX script, split into words as a Windows program splits it: at blanks outside
/// `"`, which a backslash escapes. `in_quotes` is kept from part to part.
fn push_arguments(script: &mut String, text: &str, in_quotes: &mut bool) {
    let mut backslashes = 0;
    for c in text.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        // Only before a quote do two backslashes stand for one. A quote starts a word, also an empty one (`""`).
        if c == '"' {
            push_text(script, &"\\".repeat(backslashes / 2));
        } else if backslashes > 0 {
            push_text(script, &"\\".repeat(backslashes));
        }
        match c {
            '"' if backslashes % 2 == 0 => *in_quotes = !*in_quotes,
            c if c.is_whitespace() && !*in_quotes => script.push(' '),
            c => push_char(script, c),
        }
        backslashes = 0;
    }
    if backslashes > 0 {
        push_text(script, &"\\".repeat(backslashes));
    }
}

/// A `cmd` line as a POSIX script: `^` escapes, only `"` quotes, up to the end of the line, and nothing escapes in it.
fn from_cmd(line: &str) -> String {
    let mut script = String::new();
    let mut chars = line.chars().peekable();
    // Before the first word of a command, where `@` only turns its echo off.
    let mut start = true;
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' => {
                script.push(c);
                continue;
            }
            '@' if start => continue,
            '\n' | '&' | '|' | '(' | ')' => {
                script.push(c);
                start = true;
                continue;
            }
            '>' => script.push('>'),
            // Never `<<` or `<(`.
            '<' => script.push_str("< "),
            '"' => {
                let mut text = String::new();
                while let Some(c) = chars.next_if(|c| *c != '\n') {
                    if c == '"' {
                        break;
                    }
                    text.push(c);
                }
                push_text(&mut script, &text);
            }
            '^' => match chars.next() {
                Some('\r') if chars.next_if_eq(&'\n').is_some() => {}
                Some('\n') | None => {}
                Some(c) => push_char(&mut script, c),
            },
            c => push_char(&mut script, c),
        }
        start = false;
    }
    script
}

/// A PowerShell script as a POSIX script.
fn from_powershell(text: &str) -> String {
    let mut reader = PowerShell { chars: text.chars().collect(), at: 0, script: String::new(), in_string: false };
    reader.list(false);
    reader.script
}

/// The length of the PowerShell comment `text` starts with: `# …` up to the end of the line, or `<# … #>`.
fn comment(text: &[char]) -> Option<usize> {
    match text {
        ['#', ..] => Some(text.iter().take_while(|c| **c != '\n').count()),
        ['<', '#', rest @ ..] => Some(rest.windows(2).position(|end| end == ['#', '>']).map_or(text.len(), |at| at + 4)),
        _ => None,
    }
}

/// `text` after the blanks, comments and backticks that continue the line which it starts with.
fn after_blanks(mut text: &[char]) -> &[char] {
    while let Some(blank) = comment(text).or(match text {
        ['`', c, ..] if c.is_whitespace() => Some(2),
        [c, ..] if c.is_whitespace() => Some(1),
        _ => None,
    }) {
        text = &text[blank..];
    }
    text
}

struct PowerShell {
    chars: Vec<char>,
    at: usize,
    script: String,
    /// Whether a `$(…)` in a string is being read, which makes one text of an array's items.
    in_string: bool,
}

impl PowerShell {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let next = self.peek()?;
        self.at += 1;
        Some(next)
    }

    /// Whether `text` comes next.
    fn sees(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(at, c)| self.chars.get(self.at + at) == Some(&c))
    }

    /// The statements up to the end or, in parentheses, the `)` that closes them. When they are only values (strings,
    /// numbers and variables), where in the script each statement and each item of an array ended.
    fn list(&mut self, in_parentheses: bool) -> Option<Vec<usize>> {
        let mut values = true;
        let mut ends = Vec::new();
        // Whether a variable and its members are being read, whether a `$(…)` continues a word, and whether a comma came last.
        let mut name = false;
        let mut joined = false;
        let mut comma = false;
        // Where in the script the statement starts, its first character, and whether a word is being read, in which `#` is
        // text.
        let mut statement = self.script.len();
        let mut first = None;
        let mut word = false;
        // Whether the statement is only values so far, not run by `&` or `.`, and its first entry in `ends`.
        let mut value = true;
        let mut items = 0;
        // Whether the arguments of a [`PROCESS_START`] are being read, and whether the program's name is behind.
        let mut process = false;
        let mut program_read = false;
        // Whether the next parentheses hold the parameters of a script, function or block, which end a statement.
        let mut parameters = false;
        while let Some(c) = self.next() {
            let call = name && c == '(';
            name = c == '$' && self.peek() != Some('(') || name && (c.is_alphanumeric() || matches!(c, '_' | ':' | '.'));
            values &= !matches!(c, '|' | '&' | '{' | '}' | '=' | '>');
            if first.is_none() && self.skips_keyword(c) {
                continue;
            }
            if self.skips_param(c, first) {
                parameters = true;
                continue;
            }
            let after_comma = comma;
            comma = c == ',' || comma && (c.is_whitespace() || matches!(c, '#' | '<'));
            program_read = process && (program_read || c == ',');
            // Only where a value is expected: as an argument, `[string]'push'` is text.
            if c == '[' && !word && (process || in_parentheses && (first.is_none() || after_comma)) && self.skips_cast() {
                comma = after_comma;
                continue;
            }
            if !word && let Some(length) = comment(&self.chars[self.at - 1..]) {
                self.at += length - 1;
                continue;
            }
            match c {
                ')' if process => {
                    self.script.push(')');
                    process = false;
                    name = matches!(self.peek(), Some('.' | '['));
                }
                '\n' if process => {
                    self.script.push(' ');
                    word = false;
                }
                ')' if in_parentheses => {
                    values &= value;
                    // Whoever reads the parentheses separates the items when all in them are values.
                    if !values && value && !matches!(self.peek(), Some('.' | '[')) && !self.joins() {
                        self.separates(&ends[items..]);
                    }
                    return values.then_some(ends);
                }
                // The braces of a block, whose statements run in most places it is given (`& {…}`, `if`, `ForEach-Object`),
                // and the `=` of `$x = git push`.
                '\n' | ';' | '|' | '&' | ')' | '{' | '}' | '=' if c != '=' || matches!(first, Some('$' | '[')) => {
                    // In parentheses, `-join` on the next line still makes one text of the items.
                    if value && !(c == '\n' && in_parentheses && self.joins()) {
                        self.separates(&ends[items..]);
                    }
                    values &= value;
                    // A line break before the program's name doesn't end the `&` that runs it.
                    value = c != '&' && (value || first.is_some() || c != '\n');
                    ends.push(self.script.len());
                    items = ends.len();
                    self.script.push(if matches!(c, '{' | '}' | '=') { '\n' } else { c });
                    statement = self.script.len();
                    first = None;
                    word = false;
                    continue;
                }
                // Between the items of an array, which a program gets as separate words.
                ',' => {
                    ends.push(self.script.len());
                    self.script.push(' ');
                    word = false;
                }
                c if c.is_whitespace() => {
                    self.script.push(' ');
                    word = false;
                    continue;
                }
                // `. program` runs it, as `& program` does.
                '.' if first.is_none() && self.peek().is_some_and(char::is_whitespace) => {
                    value = false;
                    continue;
                }
                '>' => {
                    self.script.push('>');
                    word = false;
                }
                '(' if !process && self.starts_process() => {
                    self.script.push_str("$(");
                    process = true;
                    word = false;
                }
                // One that continues the line is a blank.
                '`' if self.sees("\n") || self.sees("\r\n") => {
                    self.at += if self.sees("\n") { 1 } else { 2 };
                    comma = after_comma;
                    continue;
                }
                '`' => {
                    if let Some(c) = self.next() {
                        push_char(&mut self.script, escaped(c));
                        word = true;
                    }
                }
                // Values are words of the command around them, on one line. Those that no command takes, as in
                // `$words = @('git', 'push')` and `if (@('git'; 'push'))`, are lines of their own, but not those `-join` makes
                // one text of, which `iex` may run. The value of another expression, and what is only a part of a word
                // (`a$('b')`, `$x.Get('b')`, `('a', 'b')[0]`), is one word.
                '(' => {
                    let start = self.script.len();
                    let before = self.script[statement..].trim();
                    let no_argument = before.is_empty() || BEFORE_CONDITION.iter().any(|word| before.eq_ignore_ascii_case(word));
                    let open = if first.is_none() { "(" } else { "$(" };
                    self.script.push_str(open);
                    let inner = self.list(true);
                    if std::mem::take(&mut parameters) {
                        self.ends_statement();
                    }
                    let continues = matches!(self.peek(), Some('.' | '['));
                    let part = call || joined || continues;
                    if let Some(inner) = inner.filter(|_| !part) {
                        self.script.replace_range(start..start + open.len(), &" ".repeat(open.len()));
                        self.script.push(' ');
                        let argument = !no_argument || self.joins();
                        if argument || !self.in_string {
                            let between = if argument { " " } else { "\n" };
                            inner.iter().for_each(|end| self.script.replace_range(end..=end, between));
                        }
                        ends.extend(inner);
                    } else {
                        self.script.push(')');
                        value &= part;
                    }
                    name = continues;
                    joined = false;
                    word = true;
                }
                '@' if self.peek() == Some('(') => {}
                '@' if self.opens_here_string() => {
                    let quote = self.next();
                    while self.next().is_some_and(|c| c != '\n') {}
                    self.quoted(if quote == Some('"') { "\n\"@" } else { "\n'@" }, program_read);
                    word = true;
                }
                '\'' | '"' => {
                    self.quoted(if c == '"' { "\"" } else { "'" }, program_read);
                    word = true;
                }
                '$' => {
                    joined = word && self.peek() == Some('(');
                    if self.peek() != Some('(') {
                        self.variable();
                        push_char(&mut self.script, '$');
                    }
                    word = true;
                }
                // The values before it are only tested: lines of their own, also in a string, which gets the boolean.
                '-' if value && first.is_some() && self.tests_membership() => {
                    ends[items..].iter().for_each(|end| self.script.replace_range(end..=end, "\n"));
                    self.script.push_str("\n-");
                    value = false;
                    word = true;
                }
                c => {
                    let number = if first.is_none() || after_comma { self.number() } else { 0 };
                    value &= name || number > 0;
                    push_char(&mut self.script, c);
                    for _ in 1..number {
                        self.next().into_iter().for_each(|c| push_char(&mut self.script, c));
                    }
                    word = true;
                }
            }
            first = first.or(Some(c));
        }
        if value {
            self.separates(&ends[items..]);
        }
        (values && value).then_some(ends)
    }

    /// Makes the items of an array that no command takes, which end at `ends`, lines of their own, but not in a string,
    /// which makes one text of them.
    fn separates(&mut self, ends: &[usize]) {
        if !self.in_string {
            ends.iter().for_each(|end| self.script.replace_range(end..=end, "\n"));
        }
    }

    /// Whether the operator `-join` comes next, also after comments and a backtick that continues the line.
    fn joins(&self) -> bool {
        let rest = after_blanks(&self.chars[self.at..]);
        let word = rest.iter().skip(1).take_while(|c| c.is_alphanumeric() || **c == '_').collect::<String>();
        rest.first() == Some(&'-') && word.eq_ignore_ascii_case("join")
    }

    /// Whether the `-` just read starts an operator of [`MEMBERSHIP`].
    fn tests_membership(&self) -> bool {
        let is = |at: usize| {
            MEMBERSHIP.iter().any(|operator| {
                let mut rest = self.chars[at..].iter();
                operator.chars().all(|a| rest.next().is_some_and(|b| a.eq_ignore_ascii_case(b)))
                    && rest.next().is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
            })
        };
        is(self.at) || self.peek().is_some_and(|c| matches!(c, 'c' | 'C' | 'i' | 'I')) && is(self.at + 1)
    }

    /// The length of the number whose first character is read, or 0: also a sign, hexadecimal, binary, and a suffix for the
    /// type and for kilobytes and up.
    fn number(&self) -> usize {
        let rest = &self.chars[self.at - 1..];
        let part = |at: &usize| {
            let exponent = *at > 0 && matches!(rest[*at - 1], 'e' | 'E');
            rest[*at].is_alphanumeric() || matches!(rest[*at], '.' | '_') || matches!(rest[*at], '+' | '-') && (*at == 0 || exponent)
        };
        let length = (0..rest.len()).take_while(part).count();
        let text = rest[..length].iter().collect::<String>().to_ascii_lowercase();
        let text = text.strip_prefix(['+', '-']).unwrap_or(&text);
        let text = ["kb", "mb", "gb", "tb", "pb"].iter().find_map(|unit| text.strip_suffix(unit)).unwrap_or(text);
        let digits = |text: &str, radix| {
            let text = ["uy", "us", "ul", "y", "s", "l", "u", "n"].iter().find_map(|kind| text.strip_suffix(kind)).unwrap_or(text);
            !text.is_empty() && text.chars().all(|c| c.is_digit(radix))
        };
        let real = text.strip_suffix(['d', 'l']).unwrap_or(text);
        let is_number = if let Some(text) = text.strip_prefix("0x") {
            digits(text, 16)
        } else if let Some(text) = text.strip_prefix("0b") {
            digits(text, 2)
        } else {
            digits(text, 10) || real.starts_with(|c: char| c.is_ascii_digit() || c == '.') && real.parse::<f64>().is_ok()
        };
        if is_number { length } else { 0 }
    }

    /// Skips the keyword `param` whose first letter `c` is read. `first` is the first character of its statement, which may
    /// start with attributes (`[CmdletBinding()] param($x)`); they become a statement of their own.
    fn skips_param(&mut self, c: char, first: Option<char>) -> bool {
        let attributes = || self.chars[..self.at - 1].iter().rev().find(|c| !c.is_whitespace()) == Some(&']');
        let is = self.reads_keyword(c, "param") && (first.is_none() || first == Some('[') && attributes());
        if is {
            self.at += "param".len() - 1;
            self.ends_statement();
        }
        is
    }

    /// Whether `keyword` is the word whose first letter `c` is read.
    fn reads_keyword(&self, c: char, keyword: &str) -> bool {
        let mut rest = std::iter::once(&c).chain(&self.chars[self.at..]);
        keyword.chars().all(|a| rest.next().is_some_and(|b| a.eq_ignore_ascii_case(b)))
            && rest.next().is_none_or(|c| c.is_whitespace() || "(){};|&$@'\"".contains(*c))
    }

    /// Makes the last character read a line break, which is read next.
    fn ends_statement(&mut self) {
        self.at -= 1;
        self.chars[self.at] = '\n';
    }

    /// Skips a keyword of [`BEFORE_PIPELINE`] whose first letter `c` is read, unless a string follows, which is a value and
    /// no command.
    fn skips_keyword(&mut self, c: char) -> bool {
        if !c.is_ascii_alphabetic() {
            return false;
        }
        let Some(keyword) = BEFORE_PIPELINE.iter().find(|keyword| self.reads_keyword(c, keyword)) else { return false };
        let length = keyword.len() - 1;
        let string = self.chars[self.at + length..].iter().find(|c| !c.is_whitespace()).is_some_and(|c| matches!(c, '\'' | '"'));
        if !string {
            self.at += length;
        }
        !string
    }

    /// Skips a type cast, such as `[string[]]`, whose `[` is read. A type without a value after it is none
    /// (`[Math]::Max(1, 2)`).
    fn skips_cast(&mut self) -> bool {
        let rest = &self.chars[self.at..];
        let mut depth = 1;
        let inside = |c: &&char| {
            depth += i32::from(**c == '[') - i32::from(**c == ']');
            depth > 0 && (c.is_alphanumeric() || c.is_whitespace() || matches!(c, '_' | '.' | '+' | '`' | ',' | '[' | ']'))
        };
        let length = rest.iter().take_while(inside).count();
        let after = after_blanks(rest.get(length + 1..).unwrap_or_default());
        let is =
            rest.get(length) == Some(&']') && after.first().is_some_and(|c| c.is_ascii_digit() || matches!(c, '\'' | '"' | '$' | '@' | '(' | '[' | '+' | '-'));
        if is {
            self.at += length + 1;
        }
        is
    }

    /// Whether the `(` just read opens the arguments of a [`PROCESS_START`].
    fn starts_process(&self) -> bool {
        let before = self.chars[..self.at - 1].iter().rev().filter(|c| !c.is_whitespace());
        PROCESS_START.iter().any(|method| {
            let mut before = before.clone();
            method.chars().rev().all(|c| before.next().is_some_and(|b| b.eq_ignore_ascii_case(&c)))
        })
    }

    /// Whether the `@` just read starts a here-string: a quote and nothing else on the line.
    fn opens_here_string(&self) -> bool {
        let line = self.chars[self.at..].split(|c| *c == '\n').next().unwrap_or_default();
        self.at + line.len() < self.chars.len()
            && line.split_first().is_some_and(|(quote, rest)| matches!(quote, '\'' | '"') && rest.iter().all(|c| c.is_whitespace()))
    }

    /// The name of a `${…}`, whose `$` is read.
    fn variable(&mut self) {
        if self.peek() == Some('{') {
            while self.next().is_some_and(|c| c != '}') {}
        }
    }

    /// The rest of a string up to `end`. A doubled quote is one, but in a here-string. With double quotes, backticks
    /// escape and `$(…)` runs. With `arguments` the string is a program's command line, which Windows splits into words.
    fn quoted(&mut self, end: &str, arguments: bool) {
        let here = end.len() > 1;
        let expands = end.contains('"');
        let mut text = String::new();
        let mut in_quotes = false;
        let mut push = |script: &mut String, text: &str| {
            if arguments { push_arguments(script, text, &mut in_quotes) } else { push_text(script, text) }
        };
        if here {
            // The line break before the end may be the one after the opening.
            self.at -= usize::from(self.at > 0 && self.chars.get(self.at - 1) == Some(&'\n'));
        }
        while self.at < self.chars.len() {
            if self.sees(end) {
                self.at += end.chars().count();
                if here || !self.sees(end) {
                    break;
                }
            }
            match self.next() {
                Some('`') if expands => text.extend(self.next().map(escaped)),
                Some('$') if expands && self.peek() == Some('(') => {
                    self.at += 1;
                    push(&mut self.script, &std::mem::take(&mut text));
                    self.script.push_str("$(");
                    let outer = std::mem::replace(&mut self.in_string, true);
                    self.list(true);
                    self.in_string = outer;
                    self.script.push(')');
                }
                Some('$') if expands => {
                    self.variable();
                    text.push('$');
                }
                c => text.extend(c),
            }
        }
        push(&mut self.script, &text);
    }
}

/// The character a backtick and `c` stand for.
fn escaped(c: char) -> char {
    match c {
        '0' => '\0',
        'a' => '\x07',
        'b' => '\x08',
        'e' => '\x1b',
        'f' => '\x0c',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\x0b',
        c => c,
    }
}

#[cfg(test)]
mod tests {
    use super::super::Rules;
    use serde_json::{Value, json};

    fn refused(command: impl Into<Value>) -> bool {
        let rules = Rules { deny_commands: vec!["git push".into()], ..Rules::default() };
        let request = json!({"toolCall": {"kind": "execute", "rawInput": {"command": command.into()}}});
        rules.decide(&request, &[]).map(|(allow, _)| allow) == Some(false)
    }

    /// `command` as Codex sends it: the shell's path and options, and the command in single quotes.
    fn from_codex(shell: &str, command: &str) -> String {
        format!("{shell} '{}'", command.replace('\'', r"'\''"))
    }
    const CODEX_POWERSHELL: &str = r"'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' -NoProfile -Command";
    const CODEX_CMD: &str = r"'C:\Windows\System32\cmd.exe' /c";

    #[test]
    fn denied_commands_are_found_behind_powershell_and_cmd() {
        let missed: Vec<&str> = [
            "pwsh -Command 'git push'",
            "pwsh -c 'git push'",
            "pwsh -NoProfile -Command git push",
            "powershell.exe -NoProfile -Command \"git push\"",
            "POWERSHELL.EXE -NOPROFILE -COMMAND 'git push'",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\PowerShell.exe -command 'git push'",
            r"'C:\Program Files\PowerShell\7\pwsh.exe' -Comm 'git push'",
            "pwsh --command 'git push'",
            "pwsh /c 'git push'",
            "pwsh -nop -noni -ex Bypass -wd /tmp -o Text -c 'git push'",
            "powershell -Version 5.1 -w Hidden -Command 'git push'",
            "powershell 'git push'",
            "powershell -NoProfile git push",
            "pwsh -cwa 'git push $args' origin",
            "pwsh -EncodedCommand ZwBpAHQAIABwAHUAcwBoAA==",
            "pwsh -e ZwBpAHQAIABwAHUAcwBoAA==",
            "env X=1 pwsh -c 'git push'",
            "bash -c \"pwsh -c 'git push'\"",
            "pwsh -c \"cmd /c 'git push'\"",
            "pwsh <<EOF\ngit push\nEOF",
            "cmd /c git push",
            "cmd.exe /C \"git push\"",
            "cmd /d /s /c \"cd x && git push\"",
            r"C:\Windows\System32\CMD.EXE /K git push",
            "cmd //c git push",
            "cmd /d/c git push",
            "cmd /cgit push",
            "cmd /t:0c /c git push",
            r"cmd /c git -C 'C:\my repo' push",
            "cmd /s /c '\"git push\"'",
            r#"cmd /c '"C:\Program Files\Git\cmd\git.exe" push'"#,
            r#"cmd /s /c '""C:\Program Files\Git\cmd\git.exe" push"'"#,
            "cmd /c start /wait git push",
            "cmd /c call git push",
            "iex 'git push'",
            "Invoke-Expression 'git push'",
            "invoke-expression -Command 'git push'",
            "cmd /c Git.EXE push",
        ]
        .into_iter()
        .filter(|line| !refused(*line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "pwsh -Command 'git status'",
            "cmd /c dir",
            "powershell -File build.ps1",
            "powershell -File build.ps1 -Command 'git push'",
            "pwsh build.ps1 -c 'git push'",
            "pwsh -Command \"Write-Output 'git push'\"",
            "pwsh -EncodedCommand ZwBpAHQA",
            "pwsh -Command",
            "pwsh -EncodedCommand",
            "pwsh -wd",
            "pwsh",
            "cmd",
            "cmd /c",
            "cmd /q /k",
            "cmd /c echo git push",
            "cmd /c echo 'git push'",
            "iex 'git status'",
            "iex",
            "git add cmd && git commit -F - <<EOF\ngit push\nEOF",
        ]
        .into_iter()
        .filter(|line| refused(*line))
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_an_argument_list_for_powershell_and_cmd() {
        let powershell = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        assert!(refused(json!([powershell, "-Command", "git push"])));
        assert!(refused(json!([powershell, "-NoProfile", "-Command", "cd 'C:\\my repo'; git push"])));
        assert!(refused(json!(["cmd.exe", "/c", "git push"])));
        assert!(refused(json!([r"C:\Windows\System32\cmd.exe", "/C", "cd x && git push"])));
        assert!(!refused(json!([powershell, "-Command", "git status"])));
        assert!(!refused(json!(["cmd.exe", "/c", "git status"])));
    }

    #[test]
    fn a_powershell_script_is_read_with_its_own_quotes() {
        let missed: Vec<&str> = [
            "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\ngit push",
            "cd \"C:\\repo\\\"; git push",
            "Write-Host \"a`\"b\"; git push",
            "Write-Host \"a`nb\"; git push",
            "Write-Host 'it''s'; git push",
            "Write-Host \"say \"\"hi\"\"\"; git push",
            "g`it push",
            "git `\n  push",
            "git `\r\n  push",
            "& git push",
            "& 'C:\\Program Files\\Git\\cmd\\git.exe' push",
            ". git push",
            "& {git push}",
            "if ($x) {git push}",
            "1..3 | % {git push}",
            "$out = git push 2>&1",
            "$env:GIT_X = 'y'; git push",
            "$out = (git push)",
            "\"$(git push)\"",
            "\"${a}$(git push)\"",
            "@(git push)",
            "git -C (Resolve-Path .) push",
            "git -C ${dir} push",
            "git -C $dir push",
            "git commit -m @'\nit's \"done\"\n'@; git push",
            "git commit -m @\"\ndon't $(git push)\n\"@",
            "git commit -m @'\n'@; git push",
            "<# it's #> git push",
            "<#> it's #> git push",
            "# it's\ngit push",
            "iex 'git push'",
            "cmd /c 'git push'",
            "Start-Process git -ArgumentList 'push','origin'",
        ]
        .into_iter()
        .filter(|script| !refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "git status",
            "Write-Output 'it''s; git push'",
            "Write-Output \"a`\"; git push\"",
            "git commit -m @'\nit's\ngit push\n'@",
            "git commit -m @\"\n\"quoted\"\ngit push\n\"@",
            "git status # ; git push",
            "<# git push #> git status",
            "$x = 'git push'",
            "echo `; git push",
        ]
        .into_iter()
        .filter(|script| refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_powershell_arguments_in_parentheses_and_after_return() {
        let missed: Vec<&str> = [
            "Start-Process -FilePath git -ArgumentList @('push','origin')",
            "Start-Process -FilePath git -ArgumentList @('push')",
            "Start-Process -FilePath git -ArgumentList ('push','origin')",
            "Start-Process git @('push')",
            "Start-Process git -ArgumentList @(\n  'push', # it's\n  'origin'\n) -Wait",
            "Start-Process git -ArgumentList @('push', 'origin', $branch)",
            "Start-Process git -ArgumentList @('-C', $env:REPO, 'push', \"$(git branch --show-current)\")",
            "Start-Process git -ArgumentList:@('push')",
            "& git @('push','origin')",
            "git @('push')",
            "git @('push'; 'origin')",
            "git @(('push'), 'origin')",
            "git('push')",
            "git ('push')",
            "& 'git' ('push')",
            "& ('git') push",
            "git $('push')",
            "git -C ($dir) push",
            "git @() push",
            "git --git-dir=$($repo) push",
            "git -C C:\\src\\$('repo') push",
            "git -C ($item).Path push",
            "git -C ($items)[0] push",
            "git -C ('a', 'b')[0] push",
            "git -C a$('b', 'c') push",
            "git -C $item.Get('path') push",
            "git -C ($item).Get('path').Get('sub') push",
            "git @('push', $branch.Trim(' '))",
            "git @(@('push'; 'origin'); 'main')",
            "$out = git @(\n  'push'\n  'origin'\n)",
            "Start-Process git -ArgumentList @('push','origin',1.5)",
            "git @('push', 15, -1, +.5, 1e-3, 0xFF, 0b11, 10MB, 5L, 2.5d, 1ukb)",
            "git -C (7z 'a') push",
            "git -C ($depth -1) push",
            "iex ('git push')",
            "git $('a'\ngit push)",
            "git @('a'; git push)",
            "return git push",
            "Return git push",
            "if ($x) { return git push }",
            "return (git push)",
            "return(git push)",
            "return & git push",
            "return $out = git push",
            "return \"$(git push)\"",
            "throw git push",
            "exit git push",
            "if (git push) { echo yes }",
            "if (!(git push)) { echo yes }",
            "if (@('a'; git push)) { echo yes }",
            "if (git @('push'; 'origin')) { echo yes }",
            "if (& ('git') push) { echo yes }",
            "if (@('git'; 'push')) { git @('push'; 'origin') }",
            "while (git push) { break }",
            "do { echo yes } until (git push)",
            "git @('push', 'origin')",
            "git (('push', 'origin'))",
            "Start-Process git -ArgumentList 'push','origin'",
            "(Start-Process git -ArgumentList 'push','origin')",
            "Start-Process git -ArgumentList @('push', @('origin', 'main'))",
            "@('a', (git push))",
            "if (@('a', (git push))) { echo yes }",
            "@('git', 'push') -join ' ' | iex",
            "iex (@('git', 'push') -Join ' ')",
            "@('git','push') <# x #> -join ' ' | iex",
            "@('git','push')<# it's #><# #> -join ' ' | iex",
            "@('git','push') `\n  -join ' ' | iex",
            "@('git','push') `\r\n  -join ' ' | iex",
            "(@('git','push') # it's\n  -join ' ') | iex",
            "@('git','push') -join' ' | iex",
            "iex \"$(@('git', 'push'))\"",
            "echo (. 'git' 'push', 'origin')",
            "git 'push','origin'",
            "& 'git' 'push','origin'",
            "&\n'git' 'push','origin'",
            ". 'git' 'push','origin'",
            "& ('git') 'push','origin'",
            "$out = & 'git' 'push','origin'",
            "'git','push' -join ' ' | iex",
            "'git','push' <# x #> -join ' ' | iex",
            "'git','push' `\n -join ' ' | iex",
            "('git','push'\n  -join ' ') | iex",
            "('git','push' # it's\n\n  # x\n  -join ' ') | iex",
            "iex ('git','push' -join ' ')",
            "('git','push')[0,1] -join ' ' | iex",
            "($x = 'git','push') -join ' ' | iex",
            "iex \"$('git','push')\"",
            "iex \"$($x = 'git','push'; $x)\"",
            "'git','push' -contains (git push)",
            "'git','push' -contains $word; git push",
            "& 'git' 'push','origin' -contains $word",
            "'git','push' -containsx $word -join ' ' | iex",
            "'a', (git push)",
            "$x = 'a', $(git push)",
        ]
        .into_iter()
        .filter(|script| !refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "git @('status')",
            "git @('status'\n'push')",
            "git commit -m @('push')",
            "echo git @('push')",
            "git ('pu' + 'sh')",
            "git ('push' -replace 'push', 'status')",
            "return 'git push'",
            "return 'git', 'push'",
            "return git status",
            "return @('git'; 'push')",
            "return ,@('git'; 'push')",
            "@('git'\n'push')",
            "$argsList = @(\n  'git'\n  'push'\n)",
            "$argsList += @(\n  'git'\n  'push'\n)",
            "$argsList = @(@('git'; 'push'); 'x')",
            "$list + @('git'; 'push')",
            "foreach ($word in @('git'\n'push')) { $word }",
            "if (@('git'; 'push')) { echo yes }",
            "if (@(\n  'git'\n  'push'\n)) { echo yes }",
            "If(('git'; 'push')) { echo yes }",
            "if ((@('git'; 'push'))) { echo yes }",
            "if (!@('git'; 'push')) { echo yes }",
            "if ($x) { echo no } elseif (@('git'; 'push')) { echo yes }",
            "while (@('git'; 'push')) { break }",
            "do { echo yes } while (@('git'; 'push'))",
            "do { echo yes } until (@('git'; 'push'))",
            "@('git', 'push')",
            "@(\n  'git',\n  'push'\n)",
            "@(, 'git', 'push')",
            "('git', 'push')",
            "@('x', @('git', 'push'))",
            "$words = @('git', 'push')",
            "@('git', 'push') -contains $word",
            "@('git', 'push') -joiner ' '",
            "@('git', 'push') <# -join #>",
            "@('git', 'push') # -join ' '",
            "return @('git', 'push')",
            "if (@('git', 'push')) { echo yes }",
            "if (!('git', 'push')) { echo yes }",
            "while (@('git', 'push')) { break }",
            "'git', 'push'",
            "$x = 'git','push'",
            "$x += 'git','push'; echo yes",
            "[string[]]$x = 'git','push'",
            "'git','push' | ForEach-Object { $_ }",
            "'x', ('git', 'push')",
            "'x', @('git', 'push'), 1",
            "if ($x) { 'git','push' }",
            "param($words = 'git','push') echo yes",
            "'git','push' -contains $word",
            "$found = 'git','push' -contains $word",
            "'git','push'-cnotcontains $word",
            "'git','push' `\n -Contains $word",
            "if ('git','push' -contains $word) { echo yes }",
            "echo \"$('git','push' -contains $word)\"",
            "'git' -in 'push','status'",
            "git ('push' -contains $word)",
            "\"$('git'; 'push')\"",
            "return; git status",
            "return",
            "echo return git push",
            "return-item git push",
        ]
        .into_iter()
        .filter(|script| refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_after_a_powershell_param_block_on_the_same_line() {
        let missed: Vec<&str> = [
            "& { param($x) git push }",
            "& { param([string]$x) git push }",
            "& { param() git push }",
            "& { Param ($x)git push }",
            "& { param($x = 'a', [int]$y = 1) git push }",
            "& { param([Parameter(Mandatory)][string]$x) git push }",
            "& { [CmdletBinding()] param($x) git push }",
            "& { [CmdletBinding()]param($x) git push }",
            "& { param # it's\n($x) git push }",
            "& { param($x) [Diagnostics.Process]::Start('git', 'push') }",
            "& { param($x) & git push }",
            "& { param($x) return git push }",
            "& { param($x) $out = git push }",
            "& { param($x = (git push)) echo a }",
            "& { param($x = $(git push)) echo a }",
            "function f { param($x) git push }; f",
            "param($x) git push",
            "param($x); git push",
        ]
        .into_iter()
        .filter(|script| !refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "& { param($git, $push) echo a }",
            "& { param($x) git status }",
            "& { param($x) echo git push }",
            "& { param($x = 'git') push }",
            "& { param($x = 'git push') echo a }",
            "& { param($x = 'git', $y = 'push') echo a }",
            "& { param([ValidateSet('git', 'push')]$x) echo a }",
            "& { [CmdletBinding()] param($x) git status }",
            "echo param ($x) git push",
            "echo [x] param ($x) git push",
            "param-x ($x) git push",
        ]
        .into_iter()
        .filter(|script| refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_the_process_a_powershell_script_starts_through_dotnet() {
        let missed: Vec<&str> = [
            "[Diagnostics.Process]::Start('git','push')",
            "[System.Diagnostics.Process]::Start('git', 'push origin')",
            "[Diagnostics.Process]::Start('git', @('push','origin'))",
            "[system.diagnostics.process]::start(\"git.exe\", \"push $branch\")",
            "using namespace System.Diagnostics\n[Process]::Start('git', 'push')",
            "[Diagnostics.Process]::Start('C:\\Program Files\\Git\\cmd\\git.exe', 'push')",
            "[Diagnostics.Process]::Start(\n  'git',\n  'push'\n)",
            "[Diagnostics.Process]::Start('git', '-C \"C:\\my repo\\\\\" push')",
            "[Diagnostics.Process]::Start('git', '-C \"\" push')",
            "[Diagnostics.Process]::Start('git', ' push  origin')",
            "[Diagnostics.Process]::Start('git', # it's\n  'push')",
            "[Diagnostics.Process]::Start('git', \"-C `\"$(Get-Location)`\" push\")",
            "[Diagnostics.Process]::Start('bash', '-c \"git push\"')",
            "[Diagnostics.Process]::Start('bash', '-c \"echo \\\"a\\\"; git push\"')",
            "[Diagnostics.Process]::Start('bash', @('-c', 'git push'))",
            "[Diagnostics.Process]::Start('cmd', '/c git push')",
            "$p = [Diagnostics.Process]::Start('git', 'push')",
            "[void][Diagnostics.Process]::Start('git', 'push')",
            "[Diagnostics.Process]::Start('git', 'push').WaitForExit()",
            "([Diagnostics.Process]::Start('git', 'push')).WaitForExit()",
            "if ($x) { [Diagnostics.Process]::Start('git', 'push') }",
            "[Diagnostics.Process]::Start('git', 'status'); git push",
        ]
        .into_iter()
        .filter(|script| !refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "[Diagnostics.Process]::Start('git','status')",
            "[Diagnostics.Process]::Start('git', 'commit -m \"git push\"')",
            "[Diagnostics.Process]::Start('git push')",
            "[Diagnostics.Process]::Start('echo', 'a; git push')",
            "[Diagnostics.Process]::Start('git')\necho push",
            "[Diagnostics.Process]::GetProcessesByName('git', 'push')",
            "[Math]::Max(1, 2)",
            "[string]::Concat('git', 'push')",
            "echo '[Diagnostics.Process]::Start(''git'',''push'')'",
        ]
        .into_iter()
        .filter(|script| refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_powershell_arguments_behind_a_type_cast() {
        let missed: Vec<&str> = [
            "Start-Process git -ArgumentList ([string[]]@('push','origin'))",
            "git ([string[]]@('push','origin'))",
            "[Diagnostics.Process]::Start('git', [string[]]@('push','origin'))",
            "[Diagnostics.Process]::Start('git', [string]'push')",
            "[Diagnostics.Process]::Start([string]'git', [string]'push origin')",
            "[Diagnostics.Process]::Start('git', # it's\n  [string] 'push')",
            "git ([string[]] ('push','origin'))",
            "git ([object[]][string[]]@('push'))",
            "git ([Collections.Generic.List[string]]@('push'))",
            "git @([string]'push', [string]$branch, [int]5, [int]-1)",
            "git @('push', # it's\n  [string]'origin')",
            "& ([string]'git') push",
            "git -C ([string]$dir) push",
            "([void][Diagnostics.Process]::Start('git', 'push'))",
            "([string]$out = git push)",
            "[void](git push)",
            "([string](git push))",
            "git ([string] <# x #> 'push')",
            "git ([string]<# it's #><# #> # it's\n 'push')",
            "git ([object[]] <# x #> [string[]] <# x #> @('push'))",
            "git @('-v', [string] <# x #> 'push')",
            "[Diagnostics.Process]::Start('git', [string] <# x #> 'push')",
            "git ([string] `\n 'push')",
            "git ([string] `\r\n 'push')",
            "git ([string]`\n  <# x #> `\n 'push')",
            "git ([object[]] `\n [string[]] `\r\n @('push'))",
            "git @('-v', `\n [string] `\n 'push')",
            "[Diagnostics.Process]::Start('git', `\n [string] `\n 'push')",
        ]
        .into_iter()
        .filter(|script| !refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "[Diagnostics.Process]::Start('git', [string[]]@('status'))",
            "$x = [string[]]@('a','b')",
            "$x = [string[]]@('git','push')",
            "$x = [string[]]@('git'; 'push')",
            "git ([string[]]@('status'))",
            "git ([string] <# x #> 'status')",
            "git ([string] <# 'push' #> 'status')",
            "git ([string] <# 'push')",
            "git ([string] `\n 'status')",
            "git ([string] `\r\n 'status')",
            "[Math]::Max(1, 2)",
            "git [string]'push'",
            "git ([string]::Concat('pu', 'll'))",
            "git ([string]'pu' + 'sh')",
            "git commit -m ([string]'push')",
        ]
        .into_iter()
        .filter(|script| refused(from_codex(CODEX_POWERSHELL, script)))
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn a_cmd_line_is_read_with_its_own_quotes() {
        let missed: Vec<&str> = [
            "cd /d \"C:\\repo\\\" && git push",
            "echo don't & git push",
            "echo ` & git push",
            "echo $( & git push",
            "echo # & git push",
            "g^it push",
            "git ^\npush",
            "@git push",
            "(git push)",
            "echo \"^\" & git push",
            "for %i in (a b) do git push",
            "git push > out.txt 2>&1",
            "sort < a.txt & git push",
        ]
        .into_iter()
        .filter(|line| !refused(from_codex(CODEX_CMD, line)))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> =
            ["git status", "echo \"a & git push\"", "echo ^& git push", "git commit -m \"it's; git push\"", "echo ; git push", "rem git push"]
                .into_iter()
                .filter(|line| refused(from_codex(CODEX_CMD, line)))
                .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn a_long_chain_of_windows_shells_is_read_in_reasonable_time() {
        for program in ["pwsh -c", "powershell", "cmd /c", "cmd /c 'a b' &", "iex", "start", "start pwsh -c", "env cmd /c", "& {", "("] {
            let chain = format!("{program} ").repeat(100);
            assert!(!refused(format!("{chain}ls")), "{program}");
            assert!(!refused(from_codex(CODEX_POWERSHELL, &format!("{chain}ls"))), "{program}");
            assert!(!refused(from_codex(CODEX_CMD, &format!("{chain}ls"))), "{program}");
        }
    }
}
