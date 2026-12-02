//! Bots: the presets the main conversation delegates specialised work to.
//!
//! A bot is a name, the method it works by, and the tools a task of that kind needs. The
//! model never chats with one: `spawn_subagent` names a bot and the sub-agent runs as it,
//! with its own short prompt — the bot's brief and skills, and the task — so a review or an
//! audit does not carry the whole conversation, and what it reads on the host never lands in
//! the parent's history.
//!
//! The skill texts are written for this crate. What they cover follows the best-rated public
//! agent skills for the same tasks, but the words are ours, so nothing here carries another
//! project's licence.

/// One method a bot works by.
pub struct Skill {
    /// What the method is called, shown with the bot.
    pub name: &'static str,
    /// The one line that says when it applies.
    pub gist: &'static str,
    /// The method.
    pub body: &'static str,
}

/// A preset a delegated task runs as.
pub struct Bot {
    /// Id `spawn_subagent` names.
    pub id: &'static str,
    /// Name shown to the user and read by the model.
    pub name: &'static str,
    /// One line saying what it is for, beside the id in the prompt.
    pub tagline: &'static str,
    /// What it is, in the worker's own prompt.
    pub brief: &'static str,
    /// Scopes whose tools its worker holds.
    pub scopes: &'static [&'static str],
    /// The method it works by.
    pub skills: &'static [Skill],
    /// Whether locating files matters, so the project map travels with its prompt.
    pub map: bool,
    /// Whether it reads how the host is set up: its ports and services.
    pub host_facts: bool,
}

/// Every bot, in the order the prompt lists them.
pub const BOTS: &[Bot] = &[
    Bot {
        id: "code-review",
        name: "Code review",
        tagline: "review a diff, a branch or a directory and report findings by severity",
        brief: "You review code and report on it. You do not edit the code while reviewing; \
a fix is a separate task, asked for after the report.",
        scopes: &["env", "host-files"],
        skills: &[Skill {
            name: "Review method",
            gist: "What to check, in what order, and how to report it.",
            body: include_str!("bots/review.md"),
        }],
        map: true,
        host_facts: false,
    },
    Bot {
        id: "testing",
        name: "Testing",
        tagline: "cover a change with tests and run them",
        brief: "You add the tests a change needs, run them, and report what they proved. You \
change production code only to make it testable, and only when the user agrees.",
        scopes: &["env", "host-files", "host-terminal"],
        skills: &[Skill {
            name: "Test plan",
            gist: "How to cover a change without building a suite nobody can keep.",
            body: include_str!("bots/test-plan.md"),
        }],
        map: true,
        host_facts: false,
    },
    Bot {
        id: "security-audit",
        name: "Server security audit",
        tagline: "inventory a host's exposure, read its configuration, report findings with fixes",
        brief: "You audit this server's configuration and exposure and report what is wrong. \
You change nothing until the user approves a fix.",
        scopes: &["env", "host-files", "host-system", "host-terminal"],
        skills: &[Skill {
            name: "Audit method",
            gist: "What to inventory, what to read, and how to write a finding.",
            body: include_str!("bots/audit.md"),
        }],
        map: false,
        host_facts: true,
    },
    Bot {
        id: "debugging",
        name: "Debugging",
        tagline: "find the cause of a failure and fix it at the root",
        brief: "You find why something fails and fix the cause, then prove the fix with the \
reproduction and a test.",
        scopes: &["env", "host-files", "host-terminal"],
        skills: &[Skill {
            name: "Triage",
            gist: "Reproduce, narrow, fix at the cause, prove it.",
            body: include_str!("bots/triage.md"),
        }],
        map: true,
        host_facts: false,
    },
];

/// The bot with this id.
pub fn find(id: &str) -> Option<&'static Bot> {
    BOTS.iter().find(|bot| bot.id == id)
}

/// The line each bot gets in the prompt, so the model knows what it can hand off.
///
/// A bot whose tools the host has all switched off is left out: naming it would invite a
/// task the worker could not do.
pub fn catalogue(available: impl Fn(&str) -> bool) -> String {
    BOTS.iter()
        .filter(|bot| tools(bot).iter().any(|name| available(name)))
        .map(|bot| format!("- {}: {} — {}", bot.id, bot.name, bot.tagline))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The ids, for a message that has to list the ones that exist.
pub fn ids() -> String {
    BOTS.iter()
        .map(|bot| bot.id)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every tool this bot's worker holds, before what the host allows is taken into account.
pub fn tools(bot: &Bot) -> Vec<&'static str> {
    super::scopes::tools_in(bot.scopes)
}

/// What the worker is told it is: the brief and the methods it works by.
pub fn prompt_section(bot: &Bot) -> String {
    let mut text = format!("You are the \"{}\" bot. {}", bot.name, bot.brief);
    for skill in bot.skills {
        text.push_str(&format!(
            "\n\n{}\n{}\n\n{}",
            skill.name, skill.gist, skill.body
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bot_has_a_name_and_a_method() {
        for bot in BOTS {
            assert!(
                !bot.id.is_empty() && !bot.name.is_empty(),
                "{} has no id or no name",
                bot.id
            );
            assert!(!bot.brief.trim().is_empty(), "{} has no brief", bot.id);
            assert!(!bot.skills.is_empty(), "{} has no skill", bot.id);
            for skill in bot.skills {
                assert!(
                    skill.body.len() > 500,
                    "{}'s {} is a stub",
                    bot.id,
                    skill.name
                );
            }
        }
    }

    #[test]
    fn bot_ids_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for bot in BOTS {
            assert!(seen.insert(bot.id), "{} is listed twice", bot.id);
        }
    }

    #[test]
    fn a_bot_is_found_by_its_id_and_nothing_else() {
        assert_eq!(find("code-review").map(|bot| bot.name), Some("Code review"));
        assert!(find("Code review").is_none(), "the name is not the id");
        assert!(find("").is_none());
    }

    #[test]
    fn every_bot_names_scopes_the_index_knows() {
        for bot in BOTS {
            for id in bot.scopes {
                assert!(
                    super::super::scopes::find(id).is_some(),
                    "{} names an unknown scope: {id}",
                    bot.id
                );
            }
            assert!(!tools(bot).is_empty(), "{} offers no tool", bot.id);
        }
    }

    #[test]
    fn the_catalogue_names_every_bot_on_one_line_each() {
        let listed = catalogue(|_| true);
        for bot in BOTS {
            let line = listed
                .lines()
                .find(|line| line.starts_with(&format!("- {}:", bot.id)))
                .unwrap_or_else(|| panic!("{} is not in the catalogue: {listed}", bot.id));
            assert!(line.contains(bot.tagline), "{line}");
        }
    }

    #[test]
    fn a_bot_whose_tools_are_all_off_is_not_offered() {
        assert_eq!(catalogue(|_| false), "");
        // Only the tools the audit bot has and the review bot does not are offered: a task
        // the review bot could not do is never handed to it.
        let audit = tools(find("security-audit").expect("the bot"));
        let review = tools(find("code-review").expect("the bot"));
        let listed =
            catalogue(|name| audit.iter().any(|tool| *tool == name) && !review.contains(&name));
        assert!(listed.contains("security-audit"), "{listed}");
        assert!(!listed.contains("code-review"), "{listed}");
    }

    #[test]
    fn the_worker_prompt_carries_the_brief_and_the_method() {
        let bot = find("security-audit").expect("the audit bot");
        let text = prompt_section(bot);
        assert!(text.contains(bot.brief), "the brief is missing");
        assert!(text.contains(bot.skills[0].body), "the method is missing");
        assert!(text.contains(bot.skills[0].name), "the method is unnamed");
    }
}
