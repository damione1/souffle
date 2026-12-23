//! Makes the styles of the app rules known: the rules ship switched off, so the
//! first rewritten dictation in an app one of them covers proposes it, once.
//! Only the answer of the user switches a rule on.

use crate::db::Database;
use crate::settings::{self, AppBranchId, AppBranchRule, AppSettings, DictationPolishTemplate};
use crate::summary::{AppBranchFallback, AppBranchResolution, PolishOutcome, resolve_app_branch};

/// A rule the user may switch on for the app they just dictated in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleProposal {
    pub rule: AppBranchId,
    pub app: String,
    pub template: DictationPolishTemplate,
}

/// Without a model that answers, another style would change nothing.
fn rewrite_ran(outcome: PolishOutcome) -> bool {
    match outcome {
        PolishOutcome::Changed
        | PolishOutcome::Unchanged
        | PolishOutcome::Rejected(_)
        | PolishOutcome::TimedOut => true,
        PolishOutcome::Error(_) | PolishOutcome::Skipped(_) => false,
    }
}

/// The first switched-off rule that would give `app` another style than it has
/// now. The resolver of the dictations decides, on a trial copy.
fn select(settings: &AppSettings, app: &str, proposed: &[AppBranchId]) -> Option<StyleProposal> {
    let current = match resolve_app_branch(settings, Some(app)) {
        AppBranchResolution::Global {
            reason:
                AppBranchFallback::NoMatch
                | AppBranchFallback::InvalidPattern
                | AppBranchFallback::MissingTemplate,
            template,
        } => template?,
        AppBranchResolution::Global {
            reason: AppBranchFallback::PolishDisabled | AppBranchFallback::AppUnavailable,
            ..
        }
        | AppBranchResolution::Rule { .. }
        | AppBranchResolution::Raw { .. } => return None,
    };
    let mut trial = settings.clone();
    let mut found = None;
    for rule in settings
        .dictation_app_branches
        .iter()
        .filter(|rule| !rule.enabled)
    {
        trial.dictation_app_branches = vec![AppBranchRule {
            enabled: true,
            ..rule.clone()
        }];
        let template = match resolve_app_branch(&trial, Some(app)) {
            AppBranchResolution::Rule { template, .. } => template,
            AppBranchResolution::Raw { .. } | AppBranchResolution::Global { .. } => continue,
        };
        // One question per app, whichever of its rules it was about.
        if proposed.contains(&rule.id) {
            return None;
        }
        if found.is_none() && template.id != current.id {
            found = Some(StyleProposal {
                rule: rule.id.clone(),
                app: app.to_string(),
                template: template.clone(),
            });
        }
    }
    found
}

/// The style to propose after a dictation in `app`, recorded as proposed
/// before it is returned: whatever happens next, it does not come back.
pub fn claim(
    db: &Database,
    app: Option<&str>,
    outcome: PolishOutcome,
) -> Result<Option<StyleProposal>, String> {
    let Some(app) = app.map(str::trim).filter(|app| !app.is_empty()) else {
        return Ok(None);
    };
    if !rewrite_ran(outcome) {
        return Ok(None);
    }
    let settings = AppSettings::load(db)?;
    let Some(proposal) = select(&settings, app, &settings::proposed_app_styles(db)?) else {
        return Ok(None);
    };
    Ok(settings::record_app_style_proposed(db, &proposal.rule)?.then_some(proposal))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{AppBranchPolish, AppBranchTarget};
    use crate::summary::{PolishFailure, PolishSkip, TEMPLATE_CHAT, TEMPLATE_EMAIL};
    use crate::test_helpers::fixtures::test_db;

    fn claimed(db: &Database, app: &str) -> Option<(String, String)> {
        claim(db, Some(app), PolishOutcome::Changed)
            .unwrap()
            .map(|proposal| (proposal.rule.0, proposal.template.id))
    }

    fn style(rule: &str, template: &str) -> Option<(String, String)> {
        Some((rule.into(), template.into()))
    }

    #[test]
    fn the_first_dictation_in_an_app_proposes_its_style_once_and_switches_nothing_on() {
        let (db, _dir) = test_db();
        let before = AppSettings::load(&db).unwrap();

        assert_eq!(claimed(&db, "Slack"), style("seed-slack", TEMPLATE_CHAT));
        assert_eq!(claimed(&db, "Slack"), None, "proposed once per app");
        assert_eq!(claimed(&db, "Mail"), style("seed-mail", TEMPLATE_EMAIL));
        assert_eq!(claimed(&db, "Notes"), None, "no rule covers this app");

        let after = AppSettings::load(&db).unwrap();
        assert_eq!(after.dictation_app_branches, before.dictation_app_branches);
        assert!(
            after
                .dictation_app_branches
                .iter()
                .all(|rule| !rule.enabled)
        );

        after.save(&db).unwrap();
        assert_eq!(
            claimed(&db, "Slack"),
            None,
            "a settings save forgets nothing"
        );
    }

    #[test]
    fn a_dictation_the_model_could_not_rewrite_does_not_use_up_the_proposal() {
        let (db, _dir) = test_db();
        for outcome in [
            PolishOutcome::Skipped(PolishSkip::Disabled),
            PolishOutcome::Skipped(PolishSkip::Snippet),
            PolishOutcome::Error(PolishFailure::NoProvider),
        ] {
            assert_eq!(claim(&db, Some("Slack"), outcome).unwrap(), None);
        }
        assert_eq!(claim(&db, None, PolishOutcome::Changed).unwrap(), None);
        assert_eq!(claimed(&db, "Slack"), style("seed-slack", TEMPLATE_CHAT));
    }

    #[test]
    fn a_style_that_would_change_nothing_is_not_proposed() {
        let rule = |pattern: &str, enabled| {
            let mut rule = AppBranchRule::new(
                pattern.into(),
                AppBranchTarget::Template(settings::PolishTemplateId(TEMPLATE_CHAT.into())),
            );
            rule.enabled = enabled;
            rule
        };
        let selected = |settings: &AppSettings| select(settings, "Slack", &[]);
        let with = |rules| AppSettings {
            dictation_app_branches: rules,
            ..AppSettings::default()
        };

        let offered = with(vec![rule("slack", false)]);
        assert!(selected(&offered).is_some());

        assert_eq!(
            selected(&with(vec![rule("slack", true), rule("slack", false)])),
            None,
            "another rule already decides for this app"
        );

        let mut same_style = offered.clone();
        same_style.dictation_polish_template_id = TEMPLATE_CHAT.into();
        assert_eq!(selected(&same_style), None);

        let mut switched_off = offered.clone();
        switched_off.dictation_polish_enabled = false;
        assert_eq!(selected(&switched_off), None);

        let mut pastes_as_is = offered.clone();
        pastes_as_is.dictation_app_branches[0].polish = AppBranchPolish::Never;
        assert_eq!(selected(&pastes_as_is), None);

        let mut two_rules = offered.clone();
        two_rules.dictation_app_branches.push(rule("sla", false));
        let first = two_rules.dictation_app_branches[0].id.clone();
        assert_eq!(select(&two_rules, "Slack", &[first]), None, "once per app");
    }
}
