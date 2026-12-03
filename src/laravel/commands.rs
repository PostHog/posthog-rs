//! The `posthog:doctor` and `posthog:test` console commands.

use laravel::config::Section;
use laravel::console::{clap, Console};
use laravel::container::{Inject, Registrar};

use super::PostHogConfig;
use crate::Client;

pub(super) fn register(app: &mut Registrar) {
    app.commands().add::<Doctor>().add::<SendTest>();
}

/// Check the PostHog configuration, without a network request.
#[derive(clap::Parser)]
#[command(name = "posthog:doctor")]
pub(super) struct Doctor;

#[laravel::console::command]
impl Doctor {
    async fn handle(
        self,
        console: &mut Console,
        config: Section<PostHogConfig>,
    ) -> laravel::Result<u8> {
        let mut problems = 0;
        match config.project_token.as_deref() {
            None => {
                console.error("POSTHOG_PROJECT_TOKEN isn't set, so PostHog sends nothing.");
                problems += 1;
            }
            Some(token) if token.starts_with("phx_") => {
                console.error("POSTHOG_PROJECT_TOKEN is a personal API key. Use the project token, which starts with `phc_`.");
                problems += 1;
            }
            Some(_) => {}
        }
        if let Some(host) = config.host.as_deref() {
            if !(host.starts_with("https://") || host.starts_with("http://")) {
                console.error("POSTHOG_HOST must be an HTTP or HTTPS URL.");
                problems += 1;
            }
        }
        if !config.enabled {
            console.warn("POSTHOG_ENABLED is false, so PostHog sends nothing.");
        }
        if problems > 0 {
            return Ok(1);
        }
        console.success("PostHog is configured. No network check was made; run `posthog:test --send` to send a test event.");
        Ok(0)
    }
}

/// Send one test event to PostHog, without user data.
#[derive(clap::Parser)]
#[command(name = "posthog:test")]
pub(super) struct SendTest {
    /// Allow the event to be sent.
    #[arg(long)]
    send: bool,
}

#[laravel::console::command]
impl SendTest {
    async fn handle(
        self,
        console: &mut Console,
        config: Section<PostHogConfig>,
        posthog: Inject<Client>,
    ) -> laravel::Result<u8> {
        if !self.send {
            console.error("Pass `--send` to send a test event to PostHog.");
            return Ok(1);
        }
        if !config.sends() {
            console.error("PostHog is disabled or has no project token, so nothing was sent.");
            return Ok(1);
        }
        let distinct_id = format!("posthog-test-{}", uuid::Uuid::new_v4());
        let event = crate::Event::new("posthog test event", distinct_id.as_str());
        match posthog.capture_immediate(event).await {
            Ok(_) => {
                console.success(format!("Sent a `posthog test event` for `{distinct_id}`."));
                Ok(0)
            }
            Err(error) => {
                console.error(format!("PostHog didn't accept the test event: {error}"));
                Ok(1)
            }
        }
    }
}
