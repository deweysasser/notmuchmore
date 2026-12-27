//! Asks for the settings that a first run needs (§11.2).

use crate::config::Config;
use crate::error::{Error, IoContext, Result};
use std::io::{BufRead, Write};

/// Asks one question. An empty answer means the current value.
fn ask(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    question: &str,
    current: &str,
) -> Result<String> {
    write!(out, "{question} [{current}]: ")?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line).at("standard input")? == 0 {
        return Err(Error::msg(
            "\nError: the input ended before all questions were answered. Nothing was changed.",
        ));
    }
    let line = line.trim();
    Ok(if line.is_empty() { current } else { line }.to_owned())
}

pub fn run(config: &mut Config, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    let current = |c: &Config, key: &str| c.get(key).unwrap_or_default();
    let mut answers: Vec<(&str, Vec<String>)> = Vec::new();
    for (key, question) in [
        ("user.name", "Your full name"),
        ("user.primary_email", "Your primary email address"),
    ] {
        let value = ask(input, out, question, &current(config, key))?;
        answers.push((key, vec![value]));
    }

    let mut others = Vec::new();
    let mut known = config.list("user.other_email").into_iter();
    loop {
        let old = known.next();
        let shown = old.as_deref().unwrap_or("Press 'Enter' if none");
        let answer = ask(input, out, "Additional email address", shown)?;
        if old.is_none() && answer == shown {
            break;
        }
        others.push(answer);
    }
    answers.push(("user.other_email", others));

    let path = ask(
        input,
        out,
        "Top-level directory of your email archive",
        &current(config, "database.path"),
    )?;
    answers.push(("database.path", vec![path]));

    for (key, question) in [
        (
            "new.tags",
            "Tags to apply to all new messages (separated by spaces)",
        ),
        (
            "search.exclude_tags",
            "Tags to exclude when searching messages (separated by spaces)",
        ),
    ] {
        let old = config.list(key);
        let answer = ask(input, out, question, &old.join(" "))?;
        // Tags in the file may contain spaces, so keep an old value whole.
        let tags = if answer == old.join(" ") {
            old
        } else {
            answer.split_whitespace().map(str::to_owned).collect()
        };
        answers.push((key, tags));
    }
    config.set_all(&answers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Env;

    #[test]
    fn asks_and_keeps_what_is_there() {
        let home = tempfile::tempdir().unwrap();
        let env = Env([("HOME".into(), home.path().into())].into());
        let answer = |text: &str| -> Result<String> {
            let mut config = Config::load_or_new(None, env.clone())?;
            let mut out = Vec::new();
            run(&mut config, &mut text.as_bytes(), &mut out)?;
            Ok(String::from_utf8(out).unwrap())
        };
        let file = home.path().join(".notmuch-config");

        assert!(answer("Tester\n").is_err());
        assert!(!file.exists());

        answer("Tester\nt@x\na@x\nb;c@x\n\n/mail\ninbox new\n\n").unwrap();
        let load = || Config::load(None, env.clone()).unwrap();
        let c = load();
        assert_eq!(c.get("user.name").as_deref(), Some("Tester"));
        assert_eq!(c.list("user.other_email"), ["a@x", "b;c@x"]);
        assert_eq!(c.get("database.path").as_deref(), Some("/mail"));
        assert_eq!(c.list("new.tags"), ["inbox", "new"]);
        assert_eq!(
            c.list("search.exclude_tags"),
            [] as [std::string::String; 0]
        );

        // Pressing only Enter changes nothing, comments included.
        let text = std::fs::read_to_string(&file).unwrap();
        let shown = answer(&"\n".repeat(8)).unwrap();
        assert!(shown.contains("[inbox new]"), "{shown}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }
}
