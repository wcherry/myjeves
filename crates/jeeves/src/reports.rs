//! Saves finished research reports to the user's Neutrino Drive folder,
//! when their Neutrino connection has one. Hooked in as a notifier: it sees
//! every finished job and acts on completed research.

use std::sync::Arc;

use jeeves_core::store::AuditEntry;
use jeeves_core::{Config, JobKind, Notice, Notifier, Secrets, Store};

/// Hands each notice to several notifiers (push, report saving).
pub struct Fanout(pub Vec<Arc<dyn Notifier>>);

impl Notifier for Fanout {
    fn notify(&self, notice: Notice) {
        for n in &self.0 {
            n.notify(notice.clone());
        }
    }
}

pub struct ReportSaver(pub Arc<Saver>);

pub struct Saver {
    pub config: Arc<Config>,
    pub store: Arc<Store>,
    pub secrets: Arc<Secrets>,
}

/// The report's first Markdown heading, else the request, as a short title.
pub fn report_title(report: &str, prompt: &str) -> String {
    let heading = report
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('#'))
        .map(|l| {
            l.trim_start_matches('#')
                .trim()
                .replace(['*', '_', '`'], "")
        })
        .filter(|h| !h.is_empty());
    let title = heading.unwrap_or_else(|| prompt.trim().to_string());
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.chars().count() > 80 {
        format!("{}…", title.chars().take(79).collect::<String>().trim_end())
    } else {
        title
    }
}

impl Saver {
    async fn save(&self, job_id: &str, user_id: &str, prompt: &str, report: &str) {
        let creds = match self.secrets.load(user_id) {
            Ok(s) => s.neutrino.filter(|n| n.drive.is_some()),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "credentials unavailable; report not saved");
                return;
            }
        };
        let Some(creds) = creds else {
            return; // no Drive folder set up
        };
        let title = report_title(report, prompt);
        let result = async {
            let client = jeeves_neutrino::NeutrinoClient::new(&creds.url, &creds.token)?;
            jeeves_neutrino::Neutrino::new(
                client,
                self.store.clone(),
                &self.config.neutrino,
                user_id,
            )
            .with_drive(creds.drive.clone())
            .save_document(&title, report, Some(job_id))
            .await
        }
        .await;
        let (output, is_error) = match &result {
            Ok(saved) => {
                tracing::info!(job = job_id, file = %saved.id, "report saved to Neutrino Drive");
                (format!("Saved as {}", saved.name), false)
            }
            Err(e) => {
                tracing::warn!(job = job_id, error = %format!("{e:#}"), "report not saved to Neutrino Drive");
                (format!("Not saved: {e:#}"), true)
            }
        };
        // Shown on the job's page with its other actions.
        if let Err(e) = self.store.audit(&AuditEntry {
            job_id: Some(job_id.to_string()),
            event: "report_saved".into(),
            tool: Some("neutrino_drive".into()),
            class: None,
            decision: Some(if is_error { "failed" } else { "saved" }.into()),
            input: Some(title),
            output: Some(output),
            is_error,
        }) {
            tracing::error!(error = %format!("{e:#}"), "could not record the report save");
        }
    }
}

impl Notifier for ReportSaver {
    fn notify(&self, notice: Notice) {
        let Notice::JobFinished {
            job_id,
            user_id,
            kind: JobKind::Research,
            status,
            prompt,
            text: Some(report),
            ..
        } = notice
        else {
            return;
        };
        if status != "completed" || report.trim().is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let this = self.0.clone();
        runtime.spawn(async move { this.save(&job_id, &user_id, &prompt, &report).await });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_come_from_the_first_heading() {
        assert_eq!(
            report_title("Intro\n# **Kyoto** in 5 days\n## Day 1", "plan a trip"),
            "Kyoto in 5 days"
        );
        assert_eq!(
            report_title("No headings here.", "  compare   e-bikes under $2k "),
            "compare e-bikes under $2k"
        );
        assert!(report_title("", &"x".repeat(200)).ends_with('…'));
    }
}
