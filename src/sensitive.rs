//! ADR 0038 §3.1–3.2 (#881): the deterministic sensitive-content
//! judgment `taguru extract --redact` masks with and `taguru import
//! --refuse-sensitive` refuses on. Pure functions over text — no
//! model, no dictionary, no I/O — so the same document yields the
//! same matches and the same placeholders on every run (manifests
//! and checkpoints key on that, §3.5).
//!
//! - [`RuleSet`]: the versioned built-in rule set (`redact5`) in two
//!   selectable groups (`secrets`, `pii`), in the order ADR 0038 §3.1
//!   lists them, optionally extended by a user's rules (#884).
//! - [`scan`]: every accepted match, paragraph by paragraph (ADR 0003
//!   §7's splitter, so no match spans a paragraph separator),
//!   ordered by start offset, then length descending, then rule
//!   order, and accepted greedily — an overlapping later candidate
//!   keeps only what lies past the accepted match, so no byte is in
//!   two matches. A value-only rule (a
//!   credential assignment, an `Authorization` header, URL userinfo)
//!   masks its value and shadows another rule's candidate inside that
//!   value, which is how a bearer
//!   token that is also e-mail-shaped is one `authorization_header`
//!   redaction and `user:secret@host` loses its secret, not its host.
//! - [`mask`]: the redacted text and one [`Redaction`] per accepted
//!   match. The placeholder is `«redacted <rule> <hex>»` — the rule's
//!   name and a prefix of `SHA-256(segment_sha256 ‖ matched bytes)`,
//!   four hex digits unless two distinct matches of one rule collide
//!   on that prefix, in which case every placeholder of that rule in
//!   the document uses the shortest prefix that tells them all apart.
//!   A placeholder the input already carries is recognised as rule
//!   `preexisting`, left byte for byte, and counted apart.
//!
//! What the built-in set deliberately does not judge (§3.1): high-entropy
//! strings (every SHA-256 in a technical document is one), names,
//! postal addresses, dates of birth, account numbers without a check
//! digit, IP addresses, and hostnames.

use std::collections::BTreeMap;
use std::ops::{Range, RangeInclusive};
use std::sync::{LazyLock, OnceLock};

use regex::Regex;

/// The built-in rule set's version — a manifest input (ADR 0038 §3.5):
/// changing any built-in pattern is a new version, so an already
/// extracted document re-extracts instead of being reused.
///
/// History: `redact1` (#881) — the initial set; `redact2` —
/// `credential_assignment` also takes the keyword as the tail of a
/// longer identifier (`DB_PASSWORD=`) and `secret`'s `_key` family,
/// and `url_userinfo` matches the scheme case-insensitively;
/// `redact3` — a secret candidate is shadowed only when an owned span
/// holds it whole, and `private_key` also masks a key block a blank
/// line splits (an encrypted legacy PEM's headers end in one), one
/// fragment per paragraph; `redact4` — a secret that starts inside
/// an earlier accepted match and runs past it is masked from that
/// match's end on, instead of being dropped whole; `redact5`
/// (#1299) — word boundaries are ASCII, so a value directly next to
/// Japanese text matches; assignments and headers take quoted keys and
/// mask a quoted value whole; `url_userinfo` takes an empty user name;
/// `my_number` and `payment_card` are found next to other digit groups;
/// any losing candidate keeps its remainder, not only a secret.
pub(crate) const RULESET_VERSION: &str = "redact5";

/// The rule name the scanner gives a placeholder the input already
/// carries (§3.2) — never a built-in's or a user rule's name.
pub(crate) const PREEXISTING_RULE: &str = "preexisting";

/// The built-in whose key blocks [`scan`] also matches across
/// paragraph breaks ([`PEM_BLOCK`]).
const PRIVATE_KEY_RULE: &str = "private_key";

const PAYMENT_CARD_RULE: &str = "payment_card";

/// The shortest digest prefix a placeholder carries (§3.2).
const MIN_DIGEST_HEX: usize = 4;

/// Which built-in groups are on (§3.1): `--redact` alone means both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Groups {
    pub(crate) secrets: bool,
    pub(crate) pii: bool,
}

impl Groups {
    pub(crate) const BOTH: Groups = Groups {
        secrets: true,
        pii: true,
    };

    /// The `--redact [secrets|pii]` value: absent means both.
    pub(crate) fn parse(spec: Option<&str>) -> Result<Groups, String> {
        match spec {
            None | Some("") => Ok(Groups::BOTH),
            Some("secrets") => Ok(Groups {
                secrets: true,
                pii: false,
            }),
            Some("pii") => Ok(Groups {
                secrets: false,
                pii: true,
            }),
            Some(other) => Err(format!(
                "--redact takes `secrets` or `pii` (or nothing, for both), not '{other}'"
            )),
        }
    }

    /// The manifest value's group suffix: nothing for both, `:secrets`
    /// or `:pii` for one (§3.5).
    pub(crate) fn version_suffix(self) -> &'static str {
        match (self.secrets, self.pii) {
            (true, true) => "",
            (true, false) => ":secrets",
            (false, true) => ":pii",
            (false, false) => ":none",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Secrets,
    Pii,
}

/// One rule: what it matches, whether only the capture group that took
/// part is the secret (`value_only` — a credential assignment masks its
/// value only, so `password = «…»` still reads as a configuration
/// line), and an optional search inside the matched text for the spans
/// that hold (a check digit).
struct Rule {
    name: String,
    group: Group,
    regex: Regex,
    value_only: bool,
    locate: Option<LocateSpans>,
}

type LocateSpans = fn(&str) -> Vec<Range<usize>>;

struct Builtin {
    name: &'static str,
    group: Group,
    pattern: &'static str,
    value_only: bool,
    locate: Option<LocateSpans>,
}

const DIGIT_GROUPS: &str = r"(?-u:\b)[0-9]+(?:[ -][0-9]+)*(?-u:\b)";

static DIGIT_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(DIGIT_GROUPS).expect("valid digit run pattern"));

macro_rules! credential_keyword {
    () => {
        "(?:password|passwd|secret(?:_access)?_key(?:_base)?|secret|token|api[_-]?key)"
    };
}

const CREDENTIAL_ASSIGNMENT: &str = concat!(
    r#"(?ix)
    (?-u:\b) [a-z0-9_]* "#,
    credential_keyword!(),
    r#"
    (?<quoted_key> [\\"'`*]+ \]? )?
    \s* [=:]+ >? (?: \*{1,2} [\t\x20] )?
    (?:
        [\t\r\x20]* \n \s* [a-z0-9_]* "#,
    credential_keyword!(),
    r#" [\t\x20]* [=:] [\t\x20]*
      | [\t\x20]+ [a-z0-9_]* "#,
    credential_keyword!(),
    r#" [\t\x20]* [=:] [\t\x20]+
      | [\s\[\{(-]* [\\"'`]+ [a-z0-9_]* "#,
    credential_keyword!(),
    r#" [\\"'`]+ \s* [=:]+ >?
    )*
    (?:
        [\t\r\x20]* \n \s*
        ( [a-z0-9_.-]+ : [\t\x20]+ (?: " (?: [^"\\\n] | \\. )+ "? | ' (?: [^'\\\n] | \\. )+ '? | [^\s"',;]+ ) )
      | \s*
        (?:
            (?: bearer | basic | - | \| | !![a-z]+ ) [\t\x20]+
          | \( [\t\r\x20]* \n \s*
          | \\ \r? \n \s*
          | \{ \s* ["']? (?: value | default ) ["']? \s* [=:]+ >? \s*
        )?
        (?:
            " ( (?: [^"\\\n] | \\\r?\n | \\. | "" )+ ) "?
          | ' ( (?: [^'\\\n] | \\\r?\n | \\. | '' )+ ) '?
          | ( ` [^`\n]+ `? )
          | “ ( [^”\n]+ )
          | ‘ ( [^’\n]+ )
          | 「 ( [^」\n]+ )
          | 『 ( [^』\n]+ )
          | \\" ( (?: [^"\\\n] | \\[^"\\\n] | \\\\ (?: \\. | [^"\\\n] ) )+ ) (?: \\" )?
          | \[ \s* ( (?: " (?: [^"\\\n] | \\. )+ " | ' (?: [^'\\\n] | \\. )+ ' ) (?: \s* , \s* (?: " (?: [^"\\\n] | \\. )+ " | ' (?: [^'\\\n] | \\. )+ ' ) )* )
          | \[ \s+ ( [^\s"'`,;\[\]{}] [^\s"',;]* )
          | \{ \s* ( " (?: [^"\\\n] | \\. )+ " | ' (?: [^'\\\n] | \\. )+ ' ) \s* \}
          | [|>] [0-9+-]{0,2} [\t\r\x20]* \n [\t\x20]* ( [^\n]+ )
          | (
                (?: [bfru$@]{1,2} \#{0,3} | [^\s"',;«]* [:(] [\t\x20]* )
                (?: " (?: [^"\\\n] | \\. )+ "? | ' (?: [^'\\\n] | \\. )+ '? )
            )
          | (
                [^\s"',;=«$?0-9] [^\s",;=«\[]* (?: \[ [^\]\n]{0,64} \] )?
                (?:
                    (?: \x20 [^\s",;=«]+ ){0,2} [\t\x20]+ = [\t\x20]*
                    (?:
                        (?: [bfru$@]{1,2} \#{0,3} | [^\s"',;«]* \( )?
                        (?: " (?: [^"\\\n] | \\. )+ "? | ' (?: [^'\\\n] | \\. )+ '? )
                      | ` [^`\n]+ `?
                    )
                  | [\t\x20]+ = [\t\x20]* [^\s"',;«=]+
                )
            )
          | \\+ " ( [^"\n]+ )
          | \\+ ' ( [^'\n]+ )
          | ( [^\s"',;]+ )
        )
    )"#
);

static TRAILING_CREDENTIAL_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)[a-z0-9_]*",
        credential_keyword!(),
        r#"[\\"'`*]*\]?\s*(?<separator>[=:]+>?["'`]?\s*)?$"#
    ))
    .expect("valid credential key pattern")
});

static LEADING_SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^[\\"'`*]*\]?\s*[=:]"#).expect("valid separator pattern"));

/// The built-ins, in ADR 0038 §3.1's order — the tie-break order
/// [`scan`] applies between candidates starting at the same offset
/// with the same length.
const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "aws_access_key",
        group: Group::Secrets,
        pattern: r"(?-u:\b)(?:AKIA|ASIA)[0-9A-Z]{16}(?-u:\b)",
        value_only: false,
        locate: None,
    },
    Builtin {
        name: "github_token",
        group: Group::Secrets,
        pattern: r"(?-u:\b)(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,})(?-u:\b)",
        value_only: false,
        locate: None,
    },
    Builtin {
        name: "openai_key",
        group: Group::Secrets,
        pattern: r"(?-u:\b)sk-[A-Za-z0-9_-]{20,}(?-u:\b)",
        value_only: false,
        locate: None,
    },
    Builtin {
        name: "slack_token",
        group: Group::Secrets,
        pattern: r"(?-u:\b)xox[abpr]-[A-Za-z0-9-]{10,}(?-u:\b)",
        value_only: false,
        locate: None,
    },
    Builtin {
        name: "google_api_key",
        group: Group::Secrets,
        pattern: r"(?-u:\b)AIza[0-9A-Za-z_-]{35}(?-u:\b{end-half})",
        value_only: false,
        locate: None,
    },
    Builtin {
        name: "private_key",
        group: Group::Secrets,
        pattern: r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        value_only: false,
        locate: None,
    },
    Builtin {
        // Three base64url segments; `eyJ` is base64url for `{"`, so a
        // header and a payload that start with it decode to a JSON
        // object — the "first two decoding to `{`" test, by prefix.
        name: "jwt",
        group: Group::Secrets,
        pattern: r"(?-u:\b)eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}(?-u:\b)",
        value_only: false,
        locate: None,
    },
    Builtin {
        // The keyword may end a longer identifier (`DB_PASSWORD=`,
        // `GITHUB_TOKEN=`, `client_secret=`): `\b` alone never matched
        // those, since `_` is a word character. It may NOT continue
        // into one (`max_tokens:`, `tokenizer:`, `password_min_length:`
        // are settings, not secrets) — the only suffixes admitted are
        // `secret`'s `_key` family (`SECRET_KEY`, `AWS_SECRET_ACCESS_KEY`,
        // `SECRET_KEY_BASE`). redact2.
        name: "credential_assignment",
        group: Group::Secrets,
        pattern: CREDENTIAL_ASSIGNMENT,
        value_only: true,
        locate: None,
    },
    Builtin {
        name: "authorization_header",
        group: Group::Secrets,
        pattern: r#"(?i)(?-u:\b)Authorization(?:[\\"'`*]*\]?\s*[=:]+>?|\\*["'`]\s*,)[\s\\"'`*\[]*(?:Bearer|Basic)\s+[\\"'`]*((?:[^\s\\"'`]|\\[^\s"'`])+)"#,
        value_only: true,
        locate: None,
    },
    Builtin {
        // The secret only; the whole `scheme://user:secret@` match is
        // owned, so the e-mail shape `secret@host` never takes the host.
        // Case-insensitive like its siblings: `HTTPS://u:p@h` carries
        // the same secret as `https://` (redact2). A `-` in the scheme
        // (`git-2fa://`) must be followed by a scheme character: with
        // case folding, `KEY-----https://` would otherwise read as one
        // scheme reaching back into a private-key block's closing
        // line, and the URL's owned span would shadow the key block.
        name: "url_userinfo",
        group: Group::Secrets,
        pattern: r#"(?i)(?-u:\b)[a-z][a-z0-9+.]*(?:-[a-z0-9+.]+)*://[^\s/:@]*:([^\s/@]+(?:@[!-~&&[^/@?#,;"'<>()|`]]+)*)@"#,
        value_only: true,
        locate: None,
    },
    Builtin {
        name: "email",
        group: Group::Pii,
        pattern: r"(?-u:\b)[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}(?-u:\b)",
        value_only: false,
        locate: None,
    },
    Builtin {
        // Japanese fixed (`03-1234-5678`, `(03) 1234-5678`), mobile
        // (`090-1234-5678`), and toll-free (`0120-123-456`) forms with
        // their separators, and international `+81 3 1234 5678` forms.
        // A bare digit run never matches: it is a date, a law article,
        // a price.
        name: "phone",
        group: Group::Pii,
        pattern: r"(?:(?-u:\b)0\d{1,4}[-‐]\d{1,4}[-‐]\d{3,4}|\(0\d{1,4}\)\s?\d{1,4}[-‐]\d{3,4}|\+\d{1,3}[- ]\d{1,4}[- ]\d{2,4}[- ]\d{3,4})(?-u:\b{end-half})",
        value_only: false,
        locate: None,
    },
    Builtin {
        name: "my_number",
        group: Group::Pii,
        pattern: DIGIT_GROUPS,
        value_only: false,
        locate: Some(my_number_spans),
    },
    Builtin {
        name: PAYMENT_CARD_RULE,
        group: Group::Pii,
        pattern: DIGIT_GROUPS,
        value_only: false,
        locate: Some(payment_card_spans),
    },
];

/// The rule set a run judges with: the built-ins of the selected
/// groups, in order, then the user's rules in file order (#884).
pub(crate) struct RuleSet {
    rules: Vec<Rule>,
    /// The full SHA-256 of the `--redact-rules` file's bytes when one
    /// was given — joined to the version (§3.5) so an edited file
    /// re-extracts exactly as a changed built-in would.
    user_digest: Option<String>,
}

impl RuleSet {
    /// The built-ins of `groups`, compiled.
    pub(crate) fn builtin(groups: Groups) -> RuleSet {
        let rules = BUILTINS
            .iter()
            .filter(|builtin| match builtin.group {
                Group::Secrets => groups.secrets,
                Group::Pii => groups.pii,
            })
            .map(|builtin| Rule {
                name: builtin.name.to_string(),
                group: builtin.group,
                regex: Regex::new(builtin.pattern).expect("built-in patterns are valid"),
                value_only: builtin.value_only,
                locate: builtin.locate,
            })
            .collect();
        RuleSet {
            rules,
            user_digest: None,
        }
    }

    /// Extends the set with a user's rules file (ADR 0038 §3.1, #884):
    /// one `name<TAB>regex` per line, `#` lines and blank lines
    /// ignored, applied after the built-ins in file order. A name is
    /// `[a-z0-9_]+` (it is written into the placeholder) and may not
    /// repeat a built-in's or an earlier line's; a pattern must
    /// compile and may not be empty. Anything else is refused with
    /// its line number — never silently skipped: a rule that does not
    /// run is text that reaches the model.
    pub(crate) fn with_user_rules(mut self, text: &str) -> Result<RuleSet, String> {
        let mut seen: Vec<(String, usize)> = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            let line_number = index + 1;
            let line = raw.trim_end_matches('\r');
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let Some((name, pattern)) = line.split_once('\t') else {
                return Err(format!(
                    "line {line_number}: expected `name<TAB>regex`, found no tab"
                ));
            };
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            {
                return Err(format!(
                    "line {line_number}: rule name '{name}' is not [a-z0-9_]+"
                ));
            }
            if RuleSet::is_builtin_name(name) {
                return Err(format!(
                    "line {line_number}: '{name}' is a built-in rule's name"
                ));
            }
            if let Some((_, first)) = seen.iter().find(|(held, _)| held == name) {
                return Err(format!(
                    "line {line_number}: rule '{name}' given twice (first at line {first})"
                ));
            }
            if pattern.is_empty() {
                return Err(format!(
                    "line {line_number}: rule '{name}' has an empty pattern"
                ));
            }
            let regex = Regex::new(pattern)
                .map_err(|error| format!("line {line_number}: rule '{name}': {error}"))?;
            seen.push((name.to_string(), line_number));
            self.rules.push(Rule {
                name: name.to_string(),
                // A user rule's group is unknown; it is held to the
                // stricter, secrets standard of shadowing in `scan`.
                group: Group::Secrets,
                regex,
                value_only: false,
                locate: None,
            });
        }
        self.user_digest = Some(crate::sha256::sha256_hex(text.as_bytes()));
        Ok(self)
    }

    /// The built-ins of `groups` plus the rules file at `path` (#884),
    /// for both `extract --redact-rules` and `import --redact-rules`:
    /// the usage-error text names the flag, the file, and the line.
    pub(crate) fn builtin_with_file(
        groups: Groups,
        path: &std::path::Path,
    ) -> Result<RuleSet, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("--redact-rules: {}: {error}", path.display()))?;
        RuleSet::builtin(groups)
            .with_user_rules(&text)
            .map_err(|message| format!("--redact-rules: {}: {message}", path.display()))
    }

    /// The manifest/checkpoint value of this set under `groups` (§3.5):
    /// [`RULESET_VERSION`], the group suffix, and `+<sha256>` of the user file
    /// when there is one — the whole digest, so two files never share
    /// a version by a truncated prefix.
    pub(crate) fn version(&self, groups: Groups) -> String {
        let mut version = format!("{RULESET_VERSION}{}", groups.version_suffix());
        if let Some(digest) = &self.user_digest {
            version.push('+');
            version.push_str(digest);
        }
        version
    }

    /// Whether `name` is a built-in's (a user rule may not repeat one,
    /// §3.1) — judged against every built-in, whichever groups are on.
    pub(crate) fn is_builtin_name(name: &str) -> bool {
        BUILTINS.iter().any(|builtin| builtin.name == name)
    }

    /// The names of the rules in this set, in order.
    #[cfg(test)]
    pub(crate) fn names(&self) -> Vec<&str> {
        self.rules.iter().map(|rule| rule.name.as_str()).collect()
    }
}

/// One accepted match in the document: the rule, the paragraph it is
/// in, and the byte span that is masked (the value group's span for a
/// value-only rule). `preexisting` marks a placeholder the input
/// already carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub(crate) rule: String,
    pub(crate) paragraph: u32,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) preexisting: bool,
}

/// One candidate span within a paragraph, before ordering: the span
/// that would be masked, the rule's order, and — for a value-only
/// rule — where its whole match ends.
struct Candidate {
    start: usize,
    end: usize,
    order: usize,
    rule: String,
    preexisting: bool,
    /// A secrets-group rule's candidate: only an owned span holding
    /// it whole shadows it (see `scan`).
    secret: bool,
    owned_until: Option<usize>,
}

/// Whether `text` carries a placeholder anywhere — the mechanical
/// pass's "a placeholder is not an entity" rule (ADR 0038 §3.3).
pub(crate) fn is_placeholder_bearing(text: &str) -> bool {
    placeholder_regex().is_match(text)
}

/// The placeholder form, matched to recognise a pre-existing one.
fn placeholder_regex() -> &'static Regex {
    static PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
    PLACEHOLDER.get_or_init(|| {
        Regex::new(r"«redacted [a-z0-9_]+ [0-9a-f]{4,64}»").expect("valid placeholder pattern")
    })
}

/// A private-key block judged over the whole text rather than one
/// paragraph: BEGIN, then only lines a PEM body can hold — an
/// RFC 1421 header (`Proc-Type: 4,ENCRYPTED`, `DEK-Info: …`), a
/// base64 run, or a blank line — then END. An encrypted legacy PEM
/// MUST put a blank line between its headers and its body, so the
/// per-paragraph `private_key` pattern never sees its BEGIN and END
/// together. The interior is held to PEM's line shapes (not `.*?`)
/// so prose that merely names a BEGIN line and, paragraphs later, an
/// END line is not swallowed whole. Leading indentation is allowed on
/// every line (an indented Markdown code block).
static PEM_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----[ \t\r]*\n(?:[ \t]*(?:[A-Za-z0-9-]+:[^\n]*|[A-Za-z0-9+/=]+)?[ \t\r]*\n)*?[ \t]*-----END [A-Z ]*PRIVATE KEY-----",
    )
    .expect("valid PEM block pattern")
});

fn unmasked_parts(
    text: &str,
    span: Range<usize>,
    placeholders: &[Range<usize>],
) -> Vec<Range<usize>> {
    let first = placeholders.partition_point(|placeholder| placeholder.end <= span.start);
    let inside: Vec<&Range<usize>> = placeholders[first..]
        .iter()
        .take_while(|placeholder| placeholder.start < span.end)
        .collect();
    if inside.is_empty() {
        return vec![span];
    }
    let mut parts = Vec::new();
    let mut from = span.start;
    for placeholder in inside {
        parts.push(from..placeholder.start.max(from));
        from = placeholder.end;
    }
    parts.push(from..span.end.max(from));
    parts.retain(|part| text[part.clone()].contains(char::is_alphanumeric));
    parts
}

/// Every accepted match in `text` (ADR 0038 §3.1's "per paragraph, in
/// a fixed order, and non-overlapping"): the scanner runs every rule
/// over one paragraph at a time, lets each value-only rule shadow the
/// other rules' candidates inside its value, orders what is
/// left by start offset ascending, then length descending, then rule
/// order (the pre-existing placeholder form first, so what is already
/// masked is never re-masked), and accepts greedily. Offsets are into
/// `text`. The one judgment made over the whole text is a private-key
/// block a blank line splits ([`PEM_BLOCK`]): it enters each
/// paragraph it touches as that paragraph's fragment of the block, so
/// every match still lies inside one paragraph and names it.
pub(crate) fn scan(text: &str, rules: &RuleSet) -> Vec<Match> {
    let key_blocks: Vec<(usize, usize, usize)> = rules
        .rules
        .iter()
        .position(|rule| rule.name == PRIVATE_KEY_RULE)
        .map(|order| {
            PEM_BLOCK
                .find_iter(text)
                .map(|found| (order, found.start(), found.end()))
                .collect()
        })
        .unwrap_or_default();
    // `find_iter` yields the blocks in start order and disjoint, so a
    // cursor walks them once over all paragraphs: blocks ending before
    // a paragraph are passed for good, and one crossing its end stays
    // at the cursor for the next paragraph.
    let mut next_block = 0usize;
    let judges_cards = rules
        .rules
        .iter()
        .any(|rule| rule.name == PAYMENT_CARD_RULE);
    let mut accepted = Vec::new();
    for span in crate::paragraph::split(text) {
        let (start, end) = (span.start as usize, span.end as usize);
        let paragraph = &text[start..end];
        let mut candidates: Vec<Candidate> = Vec::new();
        // This paragraph's fragment of each whole-text key block. A
        // block inside one paragraph duplicates the per-paragraph
        // `private_key` candidate span for span (same start, end and
        // order), and the greedy accept below drops the twin.
        while key_blocks
            .get(next_block)
            .is_some_and(|&(_, _, to)| to <= start)
        {
            next_block += 1;
        }
        for &(order, from, to) in &key_blocks[next_block..] {
            if from >= end {
                break;
            }
            let (from, to) = (from.max(start), to.min(end));
            if from < to {
                candidates.push(Candidate {
                    start: from - start,
                    end: to - start,
                    order,
                    rule: PRIVATE_KEY_RULE.to_string(),
                    preexisting: false,
                    secret: true,
                    owned_until: None,
                });
            }
        }
        for (order, rule) in rules.rules.iter().enumerate() {
            let mut resume = 0;
            while resume <= paragraph.len()
                && let Some(captures) = rule.regex.captures_at(paragraph, resume)
            {
                let whole = captures.get(0).expect("group 0 always participates");
                resume = if whole.is_empty() {
                    let skipped = paragraph[whole.end()..].chars().next();
                    whole.end() + skipped.map_or(1, char::len_utf8)
                } else {
                    whole.end()
                };
                let (value, owned_until) = if rule.value_only {
                    let value = captures.iter().flatten().last().unwrap_or(whole);
                    let rest = &paragraph[whole.end()..];
                    if is_only_brackets(value.as_str())
                        && (captures.name("quoted_key").is_some()
                            || rest.trim_start().starts_with("«redacted "))
                    {
                        continue;
                    }
                    if captures.name("quoted_key").is_some() && is_json_literal(value.as_str()) {
                        continue;
                    }
                    if let Some(key) = TRAILING_CREDENTIAL_KEY.captures(value.as_str())
                        && (key.name("separator").is_some() || LEADING_SEPARATOR.is_match(rest))
                    {
                        resume = value.start() + key.get(0).map_or(0, |key| key.start());
                    }
                    (value, Some(whole.end()))
                } else {
                    (whole, None)
                };
                let spans = match rule.locate {
                    Some(locate) => locate(value.as_str()),
                    None => std::iter::once(0..value.len()).collect(),
                };
                for span in spans {
                    candidates.push(Candidate {
                        start: value.start() + span.start,
                        end: value.start() + span.end,
                        order,
                        rule: rule.name.clone(),
                        preexisting: false,
                        secret: rule.group == Group::Secrets,
                        owned_until,
                    });
                }
            }
        }
        let placeholders: Vec<Range<usize>> = placeholder_regex()
            .find_iter(paragraph)
            .map(|found| found.range())
            .collect();
        candidates = candidates
            .into_iter()
            .flat_map(|candidate| {
                unmasked_parts(paragraph, candidate.start..candidate.end, &placeholders)
                    .into_iter()
                    .map(move |part| Candidate {
                        start: part.start,
                        end: part.end,
                        rule: candidate.rule.clone(),
                        ..candidate
                    })
            })
            .collect();
        candidates.extend(placeholders.into_iter().map(|placeholder| Candidate {
            start: placeholder.start,
            end: placeholder.end,
            order: 0,
            rule: PREEXISTING_RULE.to_string(),
            preexisting: true,
            secret: false,
            owned_until: None,
        }));
        // A value-only rule shadows another rule's candidate inside its
        // value (a pre-existing placeholder never is — what is already
        // masked stays as it is). An owner
        // is never shadowed by another owner: two owned spans that
        // overlap (`token: https://user:secret@host` — the assignment's
        // value is the URL, the URL's owned span holds the password)
        // would otherwise remove each other's candidate and leave the
        // secret in plain text; between owners the ordering below and
        // the greedy accept decide, and the earlier, longer value wins.
        let owned: Vec<(usize, Range<usize>, usize)> = candidates
            .iter()
            .filter_map(|owner| {
                let until = owner.owned_until?;
                Some((owner.order, owner.start..owner.end, until))
            })
            .collect();
        // PII that starts in the value and runs into the rest of the
        // match is shadowed too (`https://user:me@example.com` — the
        // e-mail-shaped userinfo is one redaction under the URL's rule,
        // and the host stays readable), but a secret only when the
        // value holds it whole: a secret that runs past the
        // value (`SECRET_KEY=-----BEGIN PRIVATE KEY-----…` — the
        // assignment's value is `-----BEGIN`, the key block runs on
        // past it) would otherwise leave everything beyond the value in
        // plain text. Kept, it competes with the owner's value in the
        // accept below, which trims rather than drops the loser.
        candidates.retain(|candidate| {
            candidate.preexisting
                || candidate.owned_until.is_some()
                || !owned.iter().any(|(order, value, until)| {
                    *order != candidate.order
                        && value.contains(&candidate.start)
                        && (candidate.end <= value.end || (!candidate.secret && *until > value.end))
                })
        });
        // Start ascending, then length descending — which, once the
        // starts tie, is end descending — then rule order.
        candidates.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then(b.end.cmp(&a.end))
                .then(a.order.cmp(&b.order))
        });
        let mut taken_until = 0usize;
        let first_in_paragraph = accepted.len();
        for mut candidate in candidates {
            // A candidate that starts inside an earlier-starting accepted
            // match but runs past it (`` SECRET_KEY=`-----BEGIN … `` —
            // the assignment's value starts at the backtick, the key
            // block one byte later) keeps its remainder: trimmed to
            // start where that match ends, the two spans stay disjoint
            // and together cover the whole secret. One wholly
            // inside the accepted match trims to nothing and is dropped
            // below.
            candidate.start = candidate.start.max(taken_until);
            if candidate.end <= candidate.start {
                continue;
            }
            taken_until = candidate.end;
            accepted.push(Match {
                rule: candidate.rule,
                paragraph: span.index,
                start: start + candidate.start,
                end: start + candidate.end,
                preexisting: candidate.preexisting,
            });
        }
        if judges_cards {
            let masked: Vec<Range<usize>> = accepted[first_in_paragraph..]
                .iter()
                .map(|found| found.start - start..found.end - start)
                .collect();
            accepted.extend(
                cards_left_between(paragraph, &masked)
                    .into_iter()
                    .map(|card| Match {
                        rule: PAYMENT_CARD_RULE.to_string(),
                        paragraph: span.index,
                        start: start + card.start,
                        end: start + card.end,
                        preexisting: false,
                    }),
            );
            accepted[first_in_paragraph..].sort_by_key(|found| found.start);
        }
    }
    accepted
}

/// One redaction the mask made, for the accounting (ADR 0038 §3.6):
/// rule, paragraph, the placeholder written, and the matched length —
/// never the matched text.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Redaction {
    pub(crate) rule: String,
    pub(crate) paragraph: u32,
    pub(crate) placeholder: String,
    pub(crate) bytes: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) preexisting: bool,
}

/// The redacted text and its redactions (ADR 0038 §3.2). Each accepted
/// match is replaced by `«redacted <rule> <hex>»`, the hex a prefix of
/// `SHA-256(segment_sha256 ‖ matched bytes)`: four digits, or per
/// rule the shortest prefix that tells that rule's distinct matches
/// apart, so the same secret reads as one placeholder throughout and
/// two secrets never share one. A pre-existing placeholder is kept
/// byte for byte and recorded with itself as the placeholder. The
/// replacement holds no newline, so paragraph numbering is unchanged.
pub(crate) fn mask(text: &str, segment_sha256: &str, rules: &RuleSet) -> (String, Vec<Redaction>) {
    let matches = scan(text, rules);
    // Digest every distinct matched string per rule, then choose the
    // prefix length per rule from the complete set.
    let mut digests: BTreeMap<&str, BTreeMap<&str, String>> = BTreeMap::new();
    for found in matches.iter().filter(|found| !found.preexisting) {
        let matched = &text[found.start..found.end];
        digests
            .entry(found.rule.as_str())
            .or_default()
            .entry(matched)
            .or_insert_with(|| {
                let mut salted = segment_sha256.as_bytes().to_vec();
                salted.extend_from_slice(matched.as_bytes());
                crate::sha256::sha256_hex(&salted)
            });
    }
    let prefix_len: BTreeMap<&str, usize> = digests
        .iter()
        .map(|(rule, by_match)| {
            let all: Vec<&str> = by_match.values().map(String::as_str).collect();
            (*rule, distinguishing_prefix(&all))
        })
        .collect();

    let mut redacted = String::with_capacity(text.len());
    let mut redactions = Vec::with_capacity(matches.len());
    let mut cursor = 0usize;
    for found in &matches {
        redacted.push_str(&text[cursor..found.start]);
        let matched = &text[found.start..found.end];
        let placeholder = if found.preexisting {
            matched.to_string()
        } else {
            let digest = &digests[found.rule.as_str()][matched];
            format!(
                "«redacted {} {}»",
                found.rule,
                &digest[..prefix_len[found.rule.as_str()]]
            )
        };
        redacted.push_str(&placeholder);
        redactions.push(Redaction {
            rule: found.rule.clone(),
            paragraph: found.paragraph,
            placeholder,
            bytes: matched.len(),
            preexisting: found.preexisting,
        });
        cursor = found.end;
    }
    redacted.push_str(&text[cursor..]);
    (redacted, redactions)
}

/// The shortest prefix length, at least [`MIN_DIGEST_HEX`], under
/// which every digest in `digests` is distinct — up to the full
/// digest, which is distinct by construction for distinct inputs.
fn distinguishing_prefix(digests: &[&str]) -> usize {
    let full = digests
        .iter()
        .map(|digest| digest.len())
        .max()
        .unwrap_or(MIN_DIGEST_HEX);
    for len in MIN_DIGEST_HEX..full {
        let mut seen: Vec<&str> = digests.iter().map(|digest| &digest[..len]).collect();
        seen.sort_unstable();
        if seen.windows(2).all(|pair| pair[0] != pair[1]) {
            return len;
        }
    }
    full
}

fn is_only_brackets(value: &str) -> bool {
    value.chars().all(|c| "{}[]()\\".contains(c))
}

fn is_json_literal(value: &str) -> bool {
    matches!(
        value.trim_end_matches(['}', ']']),
        "null" | "true" | "false"
    )
}

fn digit_groups(run: &str) -> Vec<Range<usize>> {
    let mut groups = Vec::new();
    let mut start = 0;
    for group in run.split([' ', '-']) {
        groups.push(start..start + group.len());
        start += group.len() + 1;
    }
    groups
}

fn leading_windows(groups: &[Range<usize>], digits: RangeInclusive<usize>) -> Vec<&[Range<usize>]> {
    let mut windows = Vec::new();
    let mut total = 0;
    for (last, group) in groups.iter().enumerate() {
        total += group.len();
        if total > *digits.end() {
            break;
        }
        if digits.contains(&total) {
            windows.push(&groups[..=last]);
        }
    }
    windows
}

fn span_of(window: &[Range<usize>]) -> Range<usize> {
    window[0].start..window[window.len() - 1].end
}

fn is_recent_year(group: &str) -> bool {
    group.len() == 4 && (group.starts_with("19") || group.starts_with("20"))
}

fn my_number_spans(run: &str) -> Vec<Range<usize>> {
    let groups = digit_groups(run);
    (0..groups.len())
        .flat_map(|first| leading_windows(&groups[first..], 12..=12))
        .filter(|window| window.iter().all(|group| group.len() % 4 == 0))
        .filter(|window| {
            !window
                .iter()
                .all(|group| is_recent_year(&run[group.clone()]))
        })
        .map(span_of)
        .filter(|span| my_number_check_digit_holds(&run[span.clone()]))
        .collect()
}

fn breaks_only_where_cards_do(window: &[Range<usize>]) -> bool {
    let mut digits = 0;
    let ends: Vec<usize> = window
        .iter()
        .map(|group| {
            digits += group.len();
            digits
        })
        .collect();
    let printed_breaks: &[usize] = match digits {
        15 => &[4, 10],
        16 => &[4, 8, 12],
        19 => &[4, 8, 12, 16],
        _ => &[],
    };
    ends[..ends.len() - 1]
        .iter()
        .all(|end| printed_breaks.contains(end))
}

fn is_pair_of_eights(window: &[Range<usize>]) -> bool {
    window.len() == 2 && window.iter().all(|group| group.len() == 8)
}

fn payment_card_spans(run: &str) -> Vec<Range<usize>> {
    let groups = digit_groups(run);
    let mut spans: Vec<Range<usize>> = (0..groups.len())
        .flat_map(|first| leading_windows(&groups[first..], 13..=19))
        .filter(|window| breaks_only_where_cards_do(window) && !is_pair_of_eights(window))
        .map(span_of)
        .collect();
    spans.retain(|span| payment_card_holds(&run[span.clone()]));
    spans.extend(cards_in_any_grouping(run));
    spans
}

fn cards_in_any_grouping(run: &str) -> Vec<Range<usize>> {
    let groups = digit_groups(run);
    let mut spans = Vec::new();
    let mut first = 0;
    while first < groups.len() {
        match leading_windows(&groups[first..], 13..=19).last() {
            Some(longest) => {
                spans.push(span_of(longest));
                first += longest.len();
            }
            None => first += 1,
        }
    }
    spans.retain(|span| payment_card_holds(&run[span.clone()]));
    spans
}

fn cards_left_between(text: &str, masked: &[Range<usize>]) -> Vec<Range<usize>> {
    let gap_starts = std::iter::once(0).chain(masked.iter().map(|span| span.end));
    let gap_ends = masked
        .iter()
        .map(|span| span.start)
        .chain(std::iter::once(text.len()));
    gap_starts
        .zip(gap_ends)
        .flat_map(|(from, until)| {
            DIGIT_RUN
                .find_iter(&text[from..until])
                .flat_map(move |run| {
                    let at = from + run.start();
                    cards_in_any_grouping(run.as_str())
                        .into_iter()
                        .map(move |card| at + card.start..at + card.end)
                })
        })
        .collect()
}

/// 個人番号's check digit (総務省令): with P1..P11 the first eleven
/// digits counted from the right and Qn = n+1 for n ≤ 6, n−5 for
/// n ≥ 7, the twelfth digit is 11 − (Σ Pn·Qn mod 11), or 0 when that
/// is 10 or 11.
fn my_number_check_digit_holds(candidate: &str) -> bool {
    let digits: Vec<u32> = candidate.chars().filter_map(|c| c.to_digit(10)).collect();
    if digits.len() != 12 {
        return false;
    }
    let sum: u32 = digits[..11]
        .iter()
        .rev()
        .enumerate()
        .map(|(index, digit)| {
            let n = index as u32 + 1;
            let q = if n <= 6 { n + 1 } else { n - 5 };
            digit * q
        })
        .sum();
    let remainder = sum % 11;
    let expected = if remainder <= 1 { 0 } else { 11 - remainder };
    digits[11] == expected
}

/// A payment card number: 13–19 digits in a known issuer range (Visa
/// 4, Mastercard 51–55 and 2221–2720, American Express 34/37, JCB
/// 3528–3589, Discover 6011/65) whose Luhn check digit holds.
fn payment_card_holds(candidate: &str) -> bool {
    let digits: Vec<u32> = candidate.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    let lead = |n: usize| -> u32 { digits[..n].iter().fold(0, |acc, d| acc * 10 + d) };
    let known_issuer = digits[0] == 4
        || (51..=55).contains(&lead(2))
        || (2221..=2720).contains(&lead(4))
        || matches!(lead(2), 34 | 37)
        || (3528..=3589).contains(&lead(4))
        || lead(4) == 6011
        || lead(2) == 65;
    if !known_issuer {
        return false;
    }
    let luhn: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(index, digit)| {
            if index % 2 == 1 {
                // The doubled digit with its own digits summed.
                const DOUBLED: [u32; 10] = [0, 2, 4, 6, 8, 1, 3, 5, 7, 9];
                DOUBLED[*digit as usize]
            } else {
                *digit
            }
        })
        .sum();
    luhn.is_multiple_of(10)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn names_of(matches: &[Match]) -> Vec<&str> {
        matches.iter().map(|found| found.rule.as_str()).collect()
    }

    fn matched<'a>(text: &'a str, found: &Match) -> &'a str {
        &text[found.start..found.end]
    }

    #[test]
    fn groups_parse_and_version_suffix() {
        assert_eq!(Groups::parse(None).unwrap(), Groups::BOTH);
        assert_eq!(Groups::parse(Some("")).unwrap(), Groups::BOTH);
        assert_eq!(
            Groups::parse(Some("secrets")).unwrap(),
            Groups {
                secrets: true,
                pii: false
            }
        );
        assert_eq!(
            Groups::parse(Some("pii")).unwrap(),
            Groups {
                secrets: false,
                pii: true
            }
        );
        assert!(Groups::parse(Some("all")).unwrap_err().contains("'all'"));
        assert_eq!(Groups::BOTH.version_suffix(), "");
        assert_eq!(
            Groups::parse(Some("secrets")).unwrap().version_suffix(),
            ":secrets"
        );
        assert_eq!(Groups::parse(Some("pii")).unwrap().version_suffix(), ":pii");
        assert_eq!(RULESET_VERSION, "redact5");
    }

    #[test]
    fn the_built_in_set_is_in_the_adrs_order_and_filters_by_group() {
        assert_eq!(
            RuleSet::builtin(Groups::BOTH).names(),
            vec![
                "aws_access_key",
                "github_token",
                "openai_key",
                "slack_token",
                "google_api_key",
                "private_key",
                "jwt",
                "credential_assignment",
                "authorization_header",
                "url_userinfo",
                "email",
                "phone",
                "my_number",
                "payment_card",
            ]
        );
        assert_eq!(
            RuleSet::builtin(Groups::parse(Some("pii")).unwrap()).names(),
            vec!["email", "phone", "my_number", "payment_card"]
        );
        assert_eq!(
            RuleSet::builtin(Groups::parse(Some("secrets")).unwrap())
                .names()
                .len(),
            10
        );
        assert!(RuleSet::is_builtin_name("email"));
        assert!(!RuleSet::is_builtin_name("employee_id"));
        assert!(!RuleSet::is_builtin_name(PREEXISTING_RULE));
    }

    #[test]
    fn secrets_match_by_shape_and_value_only_rules_mask_the_value() {
        let rules = RuleSet::builtin(Groups::BOTH);
        let text = "key AKIAIOSFODNN7EXAMPLE and ghp_abcdefghijklmnopqrstuvwxyz0123456789 \
                    and sk-abcdefghijklmnopqrstuvwxyz and xoxb-1234567890-abcdef \
                    and AIzaEXAMPLE_NOT_A_REAL_KEY_000000000000";
        let found = scan(text, &rules);
        assert_eq!(
            names_of(&found),
            vec![
                "aws_access_key",
                "github_token",
                "openai_key",
                "slack_token",
                "google_api_key"
            ]
        );
        assert_eq!(matched(text, &found[0]), "AKIAIOSFODNN7EXAMPLE");

        let text = "password = \"hunter2\"; api_key: abc123def; token=t0ken,\n\
                    Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_sig_sig\n\
                    https://user:s3cr3t@example.com/path";
        let found = scan(text, &rules);
        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|f| (f.rule.as_str(), matched(text, f)))
            .collect();
        // The bearer value is JWT-shaped and the userinfo secret is
        // e-mail-shaped: a value-only rule shadows what is inside its
        // value, so each is one redaction under the header's / the URL's
        // rule, and the URL keeps its host.
        assert_eq!(
            pairs,
            vec![
                ("credential_assignment", "hunter2"),
                ("credential_assignment", "abc123def"),
                ("credential_assignment", "t0ken"),
                (
                    "authorization_header",
                    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_sig_sig"
                ),
                ("url_userinfo", "s3cr3t"),
            ]
        );
        let text = "Authorization: Basic dXNlcjpwYXNz\nhttps://user:p4ss@example.com/";
        let found = scan(text, &rules);
        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|f| (f.rule.as_str(), matched(text, f)))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("authorization_header", "dXNlcjpwYXNz"),
                ("url_userinfo", "p4ss"),
            ]
        );
        // A JWT on its own, and a private-key block as one match.
        let text = "token is eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghij and\n\
                    -----BEGIN RSA PRIVATE KEY-----\nMIIB\nAAAA\n-----END RSA PRIVATE KEY-----\ndone";
        let found = scan(text, &rules);
        // `token is …` has no `=`/`:`, so it is not an assignment — the
        // JWT shape names it; the key block is one match.
        assert_eq!(names_of(&found), vec!["jwt", "private_key"]);
        assert!(
            matched(text, &found[1]).starts_with("-----BEGIN")
                && matched(text, &found[1]).ends_with("KEY-----")
        );
        let text = "bare eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghij here";
        assert_eq!(names_of(&scan(text, &rules)), vec!["jwt"]);
    }

    #[test]
    fn pii_rules_need_a_shape_or_a_check_digit() {
        let rules = RuleSet::builtin(Groups::parse(Some("pii")).unwrap());
        let text = "mail a.b+c@example.co.jp tel 03-1234-5678 or (03) 1234-5678 or 090-1234-5678 \
                    or 0120-123-456 or +81 3 1234 5678";
        let found = scan(text, &rules);
        assert_eq!(
            names_of(&found),
            vec!["email", "phone", "phone", "phone", "phone", "phone"]
        );
        // Bare digit runs are not phones: a date, a law article, a price.
        let text = "2026-09-05 第二条 12345678 ¥1234567890 0312345678";
        assert!(scan(text, &rules).is_empty(), "{:?}", scan(text, &rules));
        // Known-good card numbers pass Luhn; one digit off fails; an
        // unknown issuer range fails even with a valid Luhn.
        for card in [
            "4111 1111 1111 1111",
            "5555-5555-5555-4444",
            "378282246310005",
            "3530111333300000",
            "6011111111111117",
            "6500000000000002",
        ] {
            assert_eq!(
                names_of(&scan(card, &rules)),
                vec!["payment_card"],
                "{card}"
            );
        }
        // (A 12-digit tail of a card-like run can still be a valid
        // 個人番号 shape, so the assertion is "no card", not "nothing".)
        assert!(!names_of(&scan("4111 1111 1111 1112", &rules)).contains(&"payment_card"));
        assert!(
            !names_of(&scan("9111111111111110", &rules)).contains(&"payment_card"),
            "no issuer range"
        );
        // 個人番号: the check digit decides; the same digits with a
        // wrong last digit are left alone.
        let valid = valid_my_number("12345678901");
        assert_eq!(names_of(&scan(&valid, &rules)), vec!["my_number"]);
        let spaced = format!("{} {} {}", &valid[..4], &valid[4..8], &valid[8..]);
        assert_eq!(names_of(&scan(&spaced, &rules)), vec!["my_number"]);
        let last = valid.chars().last().unwrap().to_digit(10).unwrap();
        let wrong = format!("{}{}", &valid[..11], (last + 1) % 10);
        assert!(scan(&wrong, &rules).is_empty(), "{wrong}");
    }

    /// Appends the check digit the 総務省令 formula yields.
    fn valid_my_number(eleven: &str) -> String {
        for check in 0..10u32 {
            let candidate = format!("{eleven}{check}");
            if my_number_check_digit_holds(&candidate) {
                return candidate;
            }
        }
        unreachable!("one of ten digits is the check digit")
    }

    #[test]
    fn my_number_check_digit_follows_the_formula() {
        // P1..P11 from the right of 12345678901: 1,0,9,8,7,6,5,4,3,2,1;
        // Q = 2,3,4,5,6,7,2,3,4,5,6 → Σ = 2+0+36+40+42+42+10+12+12+10+6 = 212;
        // 212 mod 11 = 3 → check = 11 − 3 = 8.
        assert!(my_number_check_digit_holds("123456789018"));
        assert!(!my_number_check_digit_holds("123456789017"));
        assert!(!my_number_check_digit_holds("12345678901"));
        // A remainder of 0 or 1 yields a check digit of 0, not 11 or 10.
        let zero = valid_my_number("00000000000");
        assert_eq!(zero, "000000000000");
    }

    #[test]
    fn matching_is_per_paragraph_ordered_and_non_overlapping() {
        let rules = RuleSet::builtin(Groups::BOTH);
        // A bearer token that is also e-mail-shaped is ONE
        // authorization redaction (start offset ties: longer first,
        // then rule order — and the value span of the header rule
        // starts where the e-mail does).
        let text = "Authorization: Bearer a@b.co";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["authorization_header"]);
        assert_eq!(matched(text, &found[0]), "a@b.co");
        // A key block a blank line has split is two matches, one per
        // paragraph, and neither crosses the separator (redact3).
        let text = "-----BEGIN PRIVATE KEY-----\nAAAA\n\n-----END PRIVATE KEY-----";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["private_key", "private_key"]);
        assert_eq!(
            matched(text, &found[0]),
            "-----BEGIN PRIVATE KEY-----\nAAAA"
        );
        assert_eq!((found[0].paragraph, found[1].paragraph), (0, 1));
        assert_eq!(matched(text, &found[1]), "-----END PRIVATE KEY-----");
        let text = "x\n\n-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n\ny";
        let found = scan(text, &rules);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].paragraph, 1);
        let text = "one\n\n03-1234-5678 55555555 55554444";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["phone", "payment_card"]);
        assert_eq!((found[0].paragraph, found[1].paragraph), (1, 1));
        // Paragraph numbering: a match in the third paragraph says so.
        let text = "one\n\ntwo\n\nmail me@example.com";
        assert_eq!(scan(text, &rules)[0].paragraph, 2);
    }

    /// redact2: the assignment keyword is usually the tail of an
    /// environment-variable name (`DB_PASSWORD=`, `AWS_SECRET_ACCESS_KEY=`)
    /// — `\b` alone never matched those, `_` being a word character —
    /// and `secret`'s `_key` family counts. A keyword that continues
    /// into a longer identifier (`max_tokens:`, `tokenizer:`,
    /// `password_min_length:`) is a setting, not a secret, and stays.
    #[test]
    fn credential_assignment_takes_identifier_prefixes_but_not_suffixes() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        let text = "DB_PASSWORD=hunter2\nAWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI\nGITHUB_TOKEN=notreal\n\
                    SECRET_KEY=k1\nSECRET_KEY_BASE=k2\nclient_secret: cs\nrefresh_token = rt\n\
                    X-Api-Key: ak";
        let found = scan(text, &rules);
        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|f| (f.rule.as_str(), matched(text, f)))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("credential_assignment", "hunter2"),
                ("credential_assignment", "wJalrXUtnFEMI"),
                ("credential_assignment", "notreal"),
                ("credential_assignment", "k1"),
                ("credential_assignment", "k2"),
                ("credential_assignment", "cs"),
                ("credential_assignment", "rt"),
                ("credential_assignment", "ak"),
            ]
        );
        let text = "max_tokens: 4096\ntokenizer: bert\ntoken_count = 5\n\
                    password_min_length: 8\nsecrets_dir: /etc/x\npasswordless: true";
        assert!(
            scan(text, &rules).is_empty(),
            "{:?}",
            names_of(&scan(text, &rules))
        );
    }

    /// redact2: the URL scheme is case-insensitive like every other
    /// keyword rule — `HTTPS://user:secret@host` carries the same
    /// secret as `https://`.
    #[test]
    fn url_userinfo_matches_an_uppercase_scheme() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        for text in [
            "HTTPS://user:s3cr3t@example.com/",
            "Https://user:s3cr3t@example.com/",
            "git-2fa://user:s3cr3t@host",
            "GIT-2FA://user:s3cr3t@host",
            "svn+ssh://user:s3cr3t@host",
        ] {
            let found = scan(text, &rules);
            assert_eq!(names_of(&found), vec!["url_userinfo"], "{text}");
            assert_eq!(matched(text, &found[0]), "s3cr3t", "{text}");
        }
        // A private-key block's closing dashes running straight into a
        // URL, in either case: the key block and the userinfo secret are
        // both masked — the dashes never become part of the scheme.
        for scheme in ["https", "HTTPS"] {
            let text = format!(
                "-----BEGIN PRIVATE KEY-----\nX\n-----END PRIVATE KEY-----{scheme}://u:p@h"
            );
            let found = scan(&text, &rules);
            assert_eq!(
                names_of(&found),
                vec!["private_key", "url_userinfo"],
                "{text}"
            );
            assert_eq!(matched(&text, &found[1]), "p", "{text}");
            let (masked, _) = mask(&text, "d", &rules);
            assert!(
                !masked.contains("X\n") && !masked.contains("u:p@"),
                "{masked}"
            );
        }
    }

    /// Two value-only rules whose owned spans overlap do not shadow
    /// each other into nothing: the earlier, longer value is masked,
    /// and it holds the other's secret.
    #[test]
    fn value_only_rules_never_shadow_each_other_away() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        // The assignment's value is the whole URL; the URL's userinfo
        // owns a span inside it.
        let text = "token: https://user:s3cr3t@host";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["credential_assignment"]);
        assert_eq!(matched(text, &found[0]), "https://user:s3cr3t@host");
        // The header's value is an assignment.
        let text = "Authorization: Bearer api_key=xxx";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["authorization_header"]);
        assert_eq!(matched(text, &found[0]), "api_key=xxx");
        // Masked, neither secret survives.
        let (masked, _) = mask("token: https://user:s3cr3t@host", "d", &rules);
        assert!(!masked.contains("s3cr3t"), "{masked}");
    }

    /// A value-only rule's value shadows what lies INSIDE it and
    /// nothing that merely touches the edges of the match: a candidate
    /// starting exactly where the match ends, or ending exactly where it
    /// begins, is still its own match.
    #[test]
    fn shadowing_covers_the_owned_span_but_not_its_edges() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        // Inside: the key in the userinfo secret is the secret, once.
        let text = "https://u:AKIAIOSFODNN7EXAMPLE@h";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["url_userinfo"]);
        assert_eq!(matched(text, &found[0]), "AKIAIOSFODNN7EXAMPLE");
        // Starting exactly at the owned match's end (right after `@`).
        let text = "https://u:p@AKIAIOSFODNN7EXAMPLE";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["url_userinfo", "aws_access_key"]);
        // Ending exactly at the owned match's start (the key block's
        // closing dashes run into the scheme).
        let text = "-----BEGIN PRIVATE KEY-----\nX\n-----END PRIVATE KEY-----https://u:p@h";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["private_key", "url_userinfo"]);
        assert_eq!(matched(text, &found[1]), "p");
        // Two accepted spans that touch: the key starts on the byte the
        // key block ends on, and both are taken.
        let text = "-----BEGIN PRIVATE KEY-----\nX\n-----END PRIVATE KEY-----AKIAIOSFODNN7EXAMPLE";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["private_key", "aws_access_key"]);
        assert_eq!(found[0].end, found[1].start);
    }

    /// A candidate that starts inside an owned match but runs past its
    /// end is not shadowed: the assignment's value is only `-----BEGIN`,
    /// the key block runs on past it, and the block is what gets masked.
    #[test]
    fn a_key_block_running_past_an_assignment_is_not_shadowed() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        let text = "SECRET_KEY=-----BEGIN PRIVATE KEY-----\nMIIEbody\n-----END PRIVATE KEY-----";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["private_key"]);
        let (masked, _) = mask(text, "d", &rules);
        assert!(!masked.contains("MIIEbody"), "{masked}");
    }

    /// A key block starting one byte inside an assignment's value (the
    /// value opens with a backtick) loses the accept to the earlier
    /// value but keeps its remainder, so the key body is still masked.
    #[test]
    fn a_key_block_starting_inside_an_assignment_value_keeps_its_remainder() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        let text = "SECRET_KEY=`-----BEGIN PRIVATE KEY-----\nMIIEbody\n-----END PRIVATE KEY-----`";
        let found = scan(text, &rules);
        assert_eq!(
            names_of(&found),
            vec!["credential_assignment", "private_key"]
        );
        assert_eq!(found[0].end, found[1].start);
        let (masked, _) = mask(text, "d", &rules);
        assert!(!masked.contains("MIIEbody"), "{masked}");
    }

    /// An encrypted legacy PEM must put a blank line between its RFC 1421
    /// headers and its base64 body, so its BEGIN and END never share a
    /// paragraph: the per-paragraph pattern alone let the whole key
    /// through `--redact` and `import --refuse-sensitive`. Each paragraph
    /// it touches gets its own fragment match — offsets into the text,
    /// that paragraph's index — and the mask keeps paragraph numbering
    /// (the separator stays, every fragment's placeholder is one line).
    #[test]
    fn an_encrypted_pem_split_by_its_header_blank_line_is_masked_per_paragraph() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        let key = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\
                   DEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF\n\n\
                   MIIEowIBAAKCAQEAsecretbody+/=\nQUJDREVGR0g=\n-----END RSA PRIVATE KEY-----";
        let text = format!("intro\n\n{key}\n\noutro");
        let found = scan(&text, &rules);
        assert_eq!(names_of(&found), vec!["private_key", "private_key"]);
        assert_eq!((found[0].paragraph, found[1].paragraph), (1, 2));
        assert!(matched(&text, &found[0]).starts_with("-----BEGIN RSA PRIVATE KEY-----"));
        assert!(matched(&text, &found[0]).ends_with("0123456789ABCDEF"));
        assert!(matched(&text, &found[1]).starts_with("MIIEowIBAAKCAQEAsecretbody"));
        assert!(matched(&text, &found[1]).ends_with("-----END RSA PRIVATE KEY-----"));

        let (masked, redactions) = mask(&text, "d", &rules);
        assert!(!masked.contains("secretbody"), "{masked}");
        assert!(!masked.contains("DEK-Info"), "{masked}");
        assert_eq!(redactions.len(), 2);
        assert_eq!(
            crate::paragraph::split(&masked).len(),
            crate::paragraph::split(&text).len(),
            "masking must not renumber paragraphs: {masked}"
        );
        assert!(
            masked.starts_with("intro\n\n«redacted private_key "),
            "{masked}"
        );
        assert!(masked.ends_with("»\n\noutro"), "{masked}");

        // Prose that names a BEGIN line and, paragraphs later, an END
        // line is not a key block: the interior is not PEM-shaped.
        let prose = "The file starts with -----BEGIN PRIVATE KEY-----\n\n\
                     and a long explanation follows here.\n\n\
                     -----END PRIVATE KEY----- closes it.";
        assert!(scan(prose, &rules).is_empty(), "{:?}", scan(prose, &rules));
        // Without the secrets group there is no private_key rule, and
        // no whole-text judgment either.
        let pii = RuleSet::builtin(Groups::parse(Some("pii")).unwrap());
        assert!(scan(&text, &pii).is_empty());
    }

    #[test]
    fn mask_writes_stable_placeholders_and_records_no_content() {
        let rules = RuleSet::builtin(Groups::BOTH);
        let text = "k1 AKIAIOSFODNN7EXAMPLE again AKIAIOSFODNN7EXAMPLE other AKIAI44QH8DHBEXAMPLE\n\nmail me@example.com";
        let (redacted, redactions) = mask(text, DOC, &rules);
        assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!redacted.contains("me@example.com"));
        assert_eq!(redactions.len(), 4);
        // The same key reads as the same placeholder; a different key
        // as a different one; the e-mail under its own rule.
        assert_eq!(redactions[0].placeholder, redactions[1].placeholder);
        assert_ne!(redactions[0].placeholder, redactions[2].placeholder);
        assert!(
            redactions[0]
                .placeholder
                .starts_with("«redacted aws_access_key ")
        );
        assert!(redactions[3].placeholder.starts_with("«redacted email "));
        assert_eq!(redactions[3].paragraph, 1);
        assert_eq!(redactions[0].bytes, "AKIAIOSFODNN7EXAMPLE".len());
        assert!(!redactions[0].preexisting);
        // Four hex digits when nothing collides; no newline inside.
        assert_eq!(
            redactions[0].placeholder.len(),
            "«redacted aws_access_key 0000»".len()
        );
        assert!(!redactions.iter().any(|r| r.placeholder.contains('\n')));
        // Paragraph structure is intact.
        assert_eq!(crate::paragraph::split(&redacted).len(), 2);
        // Deterministic: the same document hash and text give the same
        // output; a different document hash gives different digits.
        assert_eq!(mask(text, DOC, &rules), mask(text, DOC, &rules));
        let other = "1111111111111111111111111111111111111111111111111111111111111111";
        assert_ne!(
            mask(text, other, &rules).1[0].placeholder,
            redactions[0].placeholder
        );
        // The record never carries the matched text.
        let json = serde_json::to_string(&redactions).unwrap();
        assert!(!json.contains("EXAMPLE") && !json.contains("example.com"));
        assert!(!json.contains("preexisting"), "false is omitted: {json}");
    }

    #[test]
    fn a_same_rule_prefix_collision_extends_every_placeholder_of_that_rule() {
        let rules = RuleSet::builtin(Groups::parse(Some("secrets")).unwrap());
        // Search for two distinct AWS keys whose salted digests share
        // their first four hex digits under DOC — deterministic, so the
        // search always lands on the same pair.
        let base = "AKIAIOSFODNN7EXAMPLE";
        let salted = |key: &str| {
            let mut bytes = DOC.as_bytes().to_vec();
            bytes.extend_from_slice(key.as_bytes());
            crate::sha256::sha256_hex(&bytes)
        };
        let base_prefix = salted(base)[..4].to_string();
        let alphabet: Vec<char> = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".chars().collect();
        let mut colliding = None;
        'outer: for a in &alphabet {
            for b in &alphabet {
                for c in &alphabet {
                    for d in &alphabet {
                        let key = format!("AKIA{a}{b}{c}{d}IOSFODNN7EXA");
                        if key != base && salted(&key)[..4] == base_prefix {
                            colliding = Some(key);
                            break 'outer;
                        }
                    }
                }
            }
        }
        let colliding = colliding.expect("a 16-bit collision within 1.7M candidates");
        let text = format!("{base} and {colliding} and {base}");
        let (redacted, redactions) = mask(&text, DOC, &rules);
        assert_eq!(redactions.len(), 3);
        assert_ne!(redactions[0].placeholder, redactions[1].placeholder);
        assert_eq!(redactions[0].placeholder, redactions[2].placeholder);
        let digits = |placeholder: &str| {
            placeholder
                .trim_end_matches('»')
                .rsplit(' ')
                .next()
                .unwrap()
                .len()
        };
        assert!(digits(&redactions[0].placeholder) > 4);
        assert_eq!(
            digits(&redactions[0].placeholder),
            digits(&redactions[1].placeholder)
        );
        assert!(!redacted.contains(base) && !redacted.contains(&colliding));
        // A third, non-colliding key of the same rule gets the same
        // (extended) width — the length is per rule per document.
        let text = format!("{base} {colliding} AKIAI44QH8DHBEXAMPLE");
        let (_, redactions) = mask(&text, DOC, &rules);
        assert_eq!(
            digits(&redactions[2].placeholder),
            digits(&redactions[0].placeholder)
        );
        assert_eq!(distinguishing_prefix(&["abcd1", "abce2"]), 4);
        assert_eq!(distinguishing_prefix(&["abcd1", "abcd2"]), 5);
        assert_eq!(
            distinguishing_prefix(&["abcd", "abcd"]),
            4,
            "identical digests: the full length"
        );
        assert_eq!(distinguishing_prefix(&[]), 4);
    }

    #[test]
    fn a_preexisting_placeholder_is_kept_and_counted_apart() {
        let rules = RuleSet::builtin(Groups::BOTH);
        let text = "was «redacted aws_access_key 1a2b» and is AKIAIOSFODNN7EXAMPLE";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec![PREEXISTING_RULE, "aws_access_key"]);
        assert!(found[0].preexisting && !found[1].preexisting);
        let (redacted, redactions) = mask(text, DOC, &rules);
        assert!(
            redacted
                .starts_with("was «redacted aws_access_key 1a2b» and is «redacted aws_access_key ")
        );
        assert_eq!(redactions[0].placeholder, "«redacted aws_access_key 1a2b»");
        assert!(redactions[0].preexisting);
        assert_eq!(redactions[0].bytes, "«redacted aws_access_key 1a2b»".len());
        // Masking the masked text again changes nothing and reports
        // every placeholder as pre-existing.
        let (again, redactions) = mask(&redacted, DOC, &rules);
        assert_eq!(again, redacted);
        assert!(redactions.iter().all(|r| r.preexisting));
        assert!(
            serde_json::to_string(&redactions[0])
                .unwrap()
                .contains("\"preexisting\":true")
        );
    }

    fn masked_with_rule_names(text: &str, rules: &RuleSet) -> String {
        let digest = Regex::new(r"«redacted ([a-z_]+) [0-9a-f]+»").unwrap();
        digest
            .replace_all(&mask(text, DOC, rules).0, "<$1>")
            .into_owned()
    }

    fn assert_masked(rules: &RuleSet, cases: &[(&str, &str)]) {
        for (text, expected) in cases {
            assert_eq!(&masked_with_rule_names(text, rules), expected, "{text}");
            let (once, _) = mask(text, DOC, rules);
            let (twice, redactions) = mask(&once, DOC, rules);
            assert_eq!(twice, once, "{text}");
            assert!(redactions.iter().all(|r| r.preexisting), "{text}");
        }
    }

    #[test]
    fn values_directly_next_to_japanese_text_are_masked() {
        let google = format!("鍵はAIza{}-です", "0".repeat(34));
        assert_masked(
            &RuleSet::builtin(Groups::BOTH),
            &[
                ("連絡先はfoo@example.comまで", "連絡先は<email>まで"),
                ("電話は03-1234-5678です", "電話は<phone>です"),
                ("代表は(03) 1234-5678まで", "代表は<phone>まで"),
                ("国際+81 3 1234 5678です", "国際<phone>です"),
                ("鍵はAKIAIOSFODNN7EXAMPLEです", "鍵は<aws_access_key>です"),
                (
                    "鍵はghp_abcdefghijklmnopqrstuvwxyz0123456789です",
                    "鍵は<github_token>です",
                ),
                (
                    "鍵はsk-abcdefghijklmnopqrstuvwxyzです",
                    "鍵は<openai_key>です",
                ),
                ("鍵はxoxb-1234567890-abcdefです", "鍵は<slack_token>です"),
                (&google, "鍵は<google_api_key>です"),
                (
                    "鍵はeyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_sig_sigです",
                    "鍵は<jwt>です",
                ),
                (
                    "設定はpassword=hunter2 です",
                    "設定はpassword=<credential_assignment> です",
                ),
                (
                    "値はAuthorization: Bearer abc です",
                    "値はAuthorization: Bearer <authorization_header> です",
                ),
                (
                    "接続先はhttps://u:s3cr3t@hです",
                    "接続先はhttps://u:<url_userinfo>@hです",
                ),
                ("番号は1234-5678-9018です", "番号は<my_number>です"),
                ("番号は5555-5555-5555-4444です", "番号は<payment_card>です"),
            ],
        );
    }

    #[test]
    fn a_quoted_key_and_the_whole_quoted_value_are_read() {
        assert_masked(
            &RuleSet::builtin(Groups::BOTH),
            &[
                (
                    r#"{"password": "hunter2", "n": 1}"#,
                    r#"{"password": "<credential_assignment>", "n": 1}"#,
                ),
                (
                    r#"{\"password\": \"correct horse\", \"n\": 1}"#,
                    r#"{\"password\": \"<credential_assignment>\", \"n\": 1}"#,
                ),
                (
                    r#"\\\"token\\\": \\\"correct horse\\\""#,
                    r#"\\\"token\\\": \\\"<credential_assignment>""#,
                ),
                (
                    r"echo password=\'correct horse\'",
                    r"echo password=\'<credential_assignment>'",
                ),
                (
                    r#"{"Authorization": "Bearer abc.def", "Accept": "x"}"#,
                    r#"{"Authorization": "Bearer <authorization_header>", "Accept": "x"}"#,
                ),
                (
                    r#".header("Authorization", "Basic abc=")"#,
                    r#".header("Authorization", "Basic <authorization_header>")"#,
                ),
                (
                    r#"Authorization: Bearer "abc.def""#,
                    r#"Authorization: Bearer "<authorization_header>""#,
                ),
                (
                    r"Authorization: Basic YWJj\/ZGVm==",
                    "Authorization: Basic <authorization_header>",
                ),
                (
                    r#""Authorization" => "Bearer abc""#,
                    r#""Authorization" => "Bearer <authorization_header>""#,
                ),
                (
                    "curl -H 'Authorization: Bearer abc' https://h",
                    "curl -H 'Authorization: Bearer <authorization_header>' https://h",
                ),
                (
                    r#"env["API_TOKEN"] = "correct horse""#,
                    r#"env["API_TOKEN"] = "<credential_assignment>""#,
                ),
                (
                    "password='correct horse battery' next",
                    "password='<credential_assignment>' next",
                ),
                (
                    r#"password="correct \" horse" next"#,
                    r#"password="<credential_assignment>" next"#,
                ),
                (
                    "password=\"correct horse\nnext line",
                    "password=\"<credential_assignment>\nnext line",
                ),
                (
                    r#"password := "correct horse""#,
                    r#"password := "<credential_assignment>""#,
                ),
                (
                    "'password' => 'correct horse',",
                    "'password' => '<credential_assignment>',",
                ),
                (
                    "**Password:** hunter2",
                    "**Password:** <credential_assignment>",
                ),
                (
                    "**Password**: hunter2",
                    "**Password**: <credential_assignment>",
                ),
            ],
        );
    }

    #[test]
    fn an_assignment_never_masks_the_wrong_word_and_leaves_the_secret() {
        assert_masked(
            &RuleSet::builtin(Groups::parse(Some("secrets")).unwrap()),
            &[
                (
                    "password = \"abc\\\r\nhunter2\"",
                    "password = \"<credential_assignment>\"",
                ),
                (
                    "password = \"\\\nhunter2\"",
                    "password = \"<credential_assignment>\"",
                ),
                (
                    "password = { \"hunter2\" }",
                    "password = { <credential_assignment> }",
                ),
                (
                    "api_key = [\n  \"hunter2\",\n  \"abc def\"\n]",
                    "api_key = [\n  <credential_assignment>\n]",
                ),
                (
                    "password: [\n  hunter2\n]",
                    "password: [\n  <credential_assignment>\n]",
                ),
                (
                    "secret:\n  - password : hunter2",
                    "secret:\n  - <credential_assignment> : <credential_assignment>",
                ),
                (
                    "\"secret\": {token : \"hunter2\"}",
                    "\"secret\": <credential_assignment> : \"<credential_assignment>\"}",
                ),
                (
                    "| Token: | password : hunter2 |",
                    "| Token: | <credential_assignment> : <credential_assignment> |",
                ),
                (
                    "password: str = secret = \"hunter2\"",
                    "password: <credential_assignment> = \"<credential_assignment>\"",
                ),
                (
                    "WHERE token = $1 AND expires_at = now()",
                    "WHERE token = <credential_assignment> AND expires_at = now()",
                ),
                (
                    "Token: `password:`hunter2",
                    "Token: <credential_assignment><credential_assignment>",
                ),
                (
                    "password: [ ab{cd ]",
                    "password: [ <credential_assignment> ]",
                ),
                (
                    "password: hunter2 and user = bob",
                    "password: <credential_assignment> and user = bob",
                ),
                (
                    "secret:\n  password: hunter2\n  name: x",
                    "secret:\n  password: <credential_assignment>\n  name: x",
                ),
                (
                    "password:\n  hunter2: x\nnext: 1",
                    "password:\n  <credential_assignment>\nnext: 1",
                ),
                (
                    "token:\n  ghp_abcdefghijklmnopqrstuvwxyz0123456789: ci",
                    "token:\n  <credential_assignment>",
                ),
                (
                    "token:\n  hunter2:\n  (rotate yearly)",
                    "token:\n  <credential_assignment>\n  (rotate yearly)",
                ),
                (
                    "API_TOKEN=\nDB_PASSWORD=\"correct horse\"",
                    "API_TOKEN=\nDB_PASSWORD=\"<credential_assignment>\"",
                ),
                (
                    "secret: token: hunter2",
                    "secret: token: <credential_assignment>",
                ),
                (
                    "DB_PASSWORD=***\nDB_HOST=db1.internal",
                    "DB_PASSWORD=<credential_assignment>\nDB_HOST=db1.internal",
                ),
                (
                    r#"api_key = ["correct horse", 'battery']"#,
                    "api_key = [<credential_assignment>]",
                ),
                (
                    r#"password = {"hunter2"}"#,
                    "password = {<credential_assignment>}",
                ),
                (
                    "token: Bearer hunter2",
                    "token: Bearer <credential_assignment>",
                ),
                (
                    "password:\n  - hunter2",
                    "password:\n  - <credential_assignment>",
                ),
                (
                    "| Password: | hunter2 |",
                    "| Password: | <credential_assignment> |",
                ),
                (
                    "password: !!str hunter2",
                    "password: !!str <credential_assignment>",
                ),
                (
                    "password: “correct horse”",
                    "password: “<credential_assignment>”",
                ),
                (
                    "password: 「correct horse」",
                    "password: 「<credential_assignment>」",
                ),
                (
                    "`password`: `correct horse` next",
                    "`password`: <credential_assignment> next",
                ),
                (
                    "secret:\n  - password: hunter2",
                    "secret:\n  - <credential_assignment> <credential_assignment>",
                ),
                (
                    "Password:\n- Password: hunter2\n- Token: abc",
                    "Password:\n- <credential_assignment> <credential_assignment>\n- Token: <credential_assignment>",
                ),
                (
                    r##""secret": {db_password: hunter2, n: x}"##,
                    r##""secret": <credential_assignment> <credential_assignment>, n: x}"##,
                ),
                (
                    "**API Token**: API-Token: hunter2",
                    "**API Token**: <credential_assignment> <credential_assignment>",
                ),
                (
                    "| Secret: | password: hunter2 |",
                    "| Secret: | <credential_assignment> <credential_assignment> |",
                ),
                (
                    "secret:\n  \"password\": \"hunter2\"",
                    "secret:\n  \"password\": \"<credential_assignment>\"",
                ),
                (
                    "'token' => ['secret' => 'hunter2']",
                    "'token' => ['secret' => '<credential_assignment>']",
                ),
                (
                    "password = (\n  \"hunter2\"\n)",
                    "password = (\n  \"<credential_assignment>\"\n)",
                ),
                (
                    "password = \\\n  \"hunter2\"",
                    "password = \\\n  \"<credential_assignment>\"",
                ),
                (
                    r##"password: { value: "hunter2" }"##,
                    r##"password: { value: "<credential_assignment>" }"##,
                ),
                (
                    "password: [ hunter2 ]",
                    "password: [ <credential_assignment> ]",
                ),
                ("password: { x", "password: <credential_assignment> x"),
                (
                    r##"const PASSWORD: &str = r#"correct horse"#;"##,
                    "const PASSWORD: <credential_assignment>#;",
                ),
                (
                    r##"let token: String = String::from("hunter2");"##,
                    "let token: <credential_assignment>);",
                ),
                (
                    "password: string = `correct horse`",
                    "password: <credential_assignment>",
                ),
                (
                    "password: Union[str, None] = hunter2",
                    "password: <credential_assignment>",
                ),
                (
                    "password: 『correct horse』",
                    "password: 『<credential_assignment>』",
                ),
                (
                    "password: ‘correct horse’",
                    "password: ‘<credential_assignment>’",
                ),
                (
                    "password: |\n  correct horse\nnext: 1",
                    "password: |\n  <credential_assignment>\nnext: 1",
                ),
                (
                    r#"password: str = "correct horse""#,
                    "password: <credential_assignment>",
                ),
                (
                    r#"const PASSWORD: &'static str = "correct horse";"#,
                    "const PASSWORD: <credential_assignment>;",
                ),
                (
                    r#"password = b"correct horse""#,
                    "password = <credential_assignment>",
                ),
                (
                    r#"password = String::from("correct horse")"#,
                    "password = <credential_assignment>)",
                ),
                (
                    r#"password="«redacted email 1a2b» horse""#,
                    r#"password="<email><credential_assignment>""#,
                ),
                (
                    r#"password="correct «redacted email 1a2b» horse""#,
                    r#"password="<credential_assignment><email><credential_assignment>""#,
                ),
            ],
        );
    }

    #[test]
    fn a_url_password_needs_no_user_name_and_may_hold_an_at_sign() {
        assert_masked(
            &RuleSet::builtin(Groups::BOTH),
            &[
                (
                    "redis://:s3cr3t@localhost:6379/0",
                    "redis://:<url_userinfo>@localhost:6379/0",
                ),
                (
                    "postgres://u:s3c@r3t@host/db",
                    "postgres://u:<url_userinfo>@host/db",
                ),
                (
                    "https://u:s3cr3t@hostです。窓口はme@example.com",
                    "https://u:<url_userinfo>@hostです。窓口は<email>",
                ),
                (
                    "https://ghp_abcdefghijklmnopqrstuvwxyz0123456789:x-oauth-basic@github.com/o/r",
                    "https://<github_token>:<url_userinfo>@github.com/o/r",
                ),
                (
                    "https://user:me@example.com",
                    "https://user:<url_userinfo>@example.com",
                ),
                (
                    "https://u:s3cr3t@host?to=me@example.com",
                    "https://u:<url_userinfo>@host?to=<email>",
                ),
            ],
        );
    }

    #[test]
    fn check_digit_numbers_are_found_next_to_other_digit_groups() {
        assert_masked(
            &RuleSet::builtin(Groups::parse(Some("pii")).unwrap()),
            &[
                ("5555 5555 5555 4444 123", "<payment_card> 123"),
                ("5555 5555 5555 4444 12/28", "<payment_card> 12/28"),
                ("5555555555554444 123", "<payment_card> 123"),
                ("3782 822463 10005 1234", "<payment_card> 1234"),
                (
                    "2026-12-28 5555 5555 5555 4444",
                    "2026-12-28 <payment_card>",
                ),
                (
                    "1234 5555-5555-5555-4444 123 1234",
                    "1234 <payment_card> 123 1234",
                ),
                (
                    "4111111111111111 5555 5555 5555 4444",
                    "<payment_card> <payment_card>",
                ),
                ("5555-55555555-4444", "<payment_card>"),
                ("03-1234-5678 5555-55555555-4444", "<phone> <payment_card>"),
                ("5555-55555555-4444 03-1234-5678", "<payment_card> <phone>"),
                (
                    "1234 5678 9018 5555-55555555-4444",
                    "<my_number> <payment_card>",
                ),
                (
                    "5555-55555555-4444 1234 5678 9018",
                    "<payment_card> <my_number>",
                ),
                ("12 34 5555-55555555-4444 56", "12 34 <payment_card> 56"),
                ("5555 555555554444 12/28", "<payment_card> 12/28"),
                (
                    "03-1234-5678 555 5555 555554 444 0120-123-456",
                    "<phone> <payment_card> <phone>",
                ),
                (
                    "0120-123-456 1234 5678 9018 03-1234-5678",
                    "<phone> <my_number> <phone>",
                ),
                ("555 5555 555554 444", "<payment_card>"),
                ("37828224 6310005 63220", "<payment_card> 63220"),
                ("378282246310 005", "<payment_card>"),
                ("55555555 55554444", "<payment_card>"),
                ("12345678 55555555 55554444", "12345678 55555555 55554444"),
                (
                    "連絡先\n\n電話 03-1234-5678 55555555 55554444 まで",
                    "連絡先\n\n電話 <phone> <payment_card> まで",
                ),
                (
                    "28695 5555 5 55555554444 51162",
                    "28695 <payment_card> 51162",
                ),
                ("token: 4111 1111 1111 1111", "token: <payment_card>"),
                ("4000 0000 0000 0000 006 1", "<payment_card> 1"),
                ("2024 1234 5678 9018 7", "2024 <my_number> 7"),
                ("20 12345678 9018", "20 <my_number>"),
                (
                    "1234 5678 9018 5555 5555 4444",
                    "<my_number> 5555 5555 4444",
                ),
                (
                    "1234 5678 9018 1111 1111 1111 1111",
                    "<my_number> 1111 1111 1111 1111",
                ),
                (
                    "4111 1111 1111 1111.foo@example.com",
                    "<payment_card><email>",
                ),
            ],
        );
    }

    #[test]
    fn ordinary_text_stays_as_it_is() {
        let rules = RuleSet::builtin(Groups::BOTH);
        for text in [
            "2026年12月28日の価格は1234567890円、第0123条、型番AB-1234-5678です",
            "2026-12-28T10:59:27.123456789Z 1766880000000 1766880000123 20261228105927",
            "123e4567-e89b-12d3-a456-426614174000",
            "5555 5555 5555 4440 125",
            "12345 5555 5555 4444 1111 22",
            "12 345 678 901 8",
            r#"{"token": {"type": "string"}, "secret": [], "password": null}"#,
            r#"{"token":true,"api_key":{"secret":false}}"#,
            r#"{"max_tokens": 4096, "token_count": 5, "tokens": ["a", "b"]}"#,
            r#"{"type": "password", "required": ["password"], "password": ""}"#,
            r#"The "token" is not a "password"; the Authorization header is."#,
            "Authorization: Bearer",
            r#"password='' user = "bob""#,
            "supports authentication, authorization, basic reporting and export",
            "{ Authorization: 'Bearer ' + value }",
            "2015 2016 2017 2018 2019 2020 2021 2022 2023 2024 2025 2026",
            "http://localhost:8080/@user",
        ] {
            assert_eq!(masked_with_rule_names(text, &rules), text);
        }
    }

    #[test]
    fn a_clean_document_is_returned_unchanged() {
        let rules = RuleSet::builtin(Groups::BOTH);
        let text = "青嶺酒造の杜氏は高瀬。\n\nsha256 e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 is a hash, \
                    10.0.0.1 an address, and 2026-09-05 a date.";
        assert!(scan(text, &rules).is_empty());
        let (redacted, redactions) = mask(text, DOC, &rules);
        assert_eq!(redacted, text);
        assert!(redactions.is_empty());
    }

    /// #884: a rules file extends the set after the built-ins; its
    /// digest joins the version; every malformed line is refused
    /// with its number, never skipped.
    #[test]
    fn user_rules_extend_the_built_ins_and_every_bad_line_is_refused() {
        let file = "# employee ids\nemp_id\t\\bEMP-\\d{6}\\b\n\nticket\t\\bTCK-[0-9]{4}\\b\n";
        let rules = RuleSet::builtin(Groups::BOTH)
            .with_user_rules(file)
            .unwrap();
        assert_eq!(rules.names().len(), 16);
        assert_eq!(&rules.names()[14..], ["emp_id", "ticket"]);
        let text = "EMP-123456 の連絡先は me@example.com、TCK-0042 参照。";
        let found = scan(text, &rules);
        assert_eq!(names_of(&found), vec!["emp_id", "email", "ticket"]);
        let (masked, redactions) = mask(text, "d", &rules);
        assert!(masked.starts_with("«redacted emp_id "), "{masked}");
        assert!(
            !masked.contains("EMP-123456") && !masked.contains("TCK-0042"),
            "{masked}"
        );
        assert_eq!(redactions[0].rule, "emp_id");
        // The version carries the file's whole digest after the group.
        let digest = crate::sha256::sha256_hex(file.as_bytes());
        assert_eq!(rules.version(Groups::BOTH), format!("redact5+{digest}"));
        assert_eq!(
            rules.version(Groups::parse(Some("pii")).unwrap()),
            format!("redact5:pii+{digest}")
        );
        assert_eq!(
            RuleSet::builtin(Groups::BOTH).version(Groups::BOTH),
            "redact5"
        );
        // A user rule cannot outrank a built-in on the same span: the
        // built-in comes first in rule order.
        let same = RuleSet::builtin(Groups::BOTH)
            .with_user_rules("mail\t[a-z]+@example\\.com\n")
            .unwrap();
        assert_eq!(names_of(&scan("me@example.com", &same)), vec!["email"]);
        // Refusals, each naming its line.
        for (file, needle) in [
            ("emp_id \\d+\n", "line 1: expected `name<TAB>regex`"),
            (
                "Emp-Id\t\\d+\n",
                "line 1: rule name 'Emp-Id' is not [a-z0-9_]+",
            ),
            ("\t\\d+\n", "line 1: rule name '' is not [a-z0-9_]+"),
            ("email\t\\d+\n", "line 1: 'email' is a built-in rule's name"),
            (
                "a\t\\d+\n\n# x\na\t\\w+\n",
                "line 4: rule 'a' given twice (first at line 1)",
            ),
            ("a\t\n", "line 1: rule 'a' has an empty pattern"),
            ("a\t(\n", "line 1: rule 'a': "),
        ] {
            let error = RuleSet::builtin(Groups::BOTH)
                .with_user_rules(file)
                .err()
                .unwrap_or_else(|| panic!("{file:?} must be refused"));
            assert!(error.contains(needle), "{file:?}: {error}");
        }
    }
}
