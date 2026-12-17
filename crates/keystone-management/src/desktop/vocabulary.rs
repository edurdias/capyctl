//! ADR 0046 / SPEC R15: fixed desktop text; the web vocabulary test checks parity.
// Keep the canonical static code beside its one reason/action pair, so the
// CLI need not duplicate the vocabulary to construct its structured error.
macro_rules! refusal_vocabulary {
    ($($code:literal => ($reason:literal, $action:literal),)*) => {
        pub(super) fn words(code: &str) -> Option<(&'static str, &'static str)> {
            public_refusal(code).map(|(_, reason, action)| (reason, action))
        }

        /// ADR 0046 / T61: fixed refusal code, reason and recovery action.
        pub fn public_refusal(code: &str) -> Option<(&'static str, &'static str, &'static str)> {
            Some(match code {
                $($code => ($code, $reason, $action),)*
                _ => return None,
            })
        }
    };
}

/// ADR 0046 / T61: grant credentials are not browser sign-in sessions.
pub fn public_grant_refusal(code: &str) -> Option<(&'static str, &'static str, &'static str)> {
    if code == "unauthenticated" {
        Some((
            "unauthenticated",
            "This desktop permission is missing, revoked or unreadable.",
            "Create the desktop permission again and save it in a private file.",
        ))
    } else {
        public_refusal(code)
    }
}

refusal_vocabulary! {
        "lmcache_unavailable:sleep_clears_cache" => ("This engine cannot be verified to preserve LMCache when it parks.", "Use an engine installation that preserves LMCache through sleep, or set lmcache to auto or off."),
        "admin_required" => ("This action needs access from the Keystone box.", "Run the administrative command on the box."),
        "sign_in_link_refused" => ("This sign-in link cannot be used.", "Run `keystone open ui` on the box to create a new link."),
        "capability_missing" => ("This host does not support the requested action.", "Update Keystone on the host and reconnect it."),
        "toolchain_missing" => ("The host is missing tools needed to install this engine.", "Install the engine’s required tools on the host, then detect it again."),
        "unauthenticated" => ("This browser is not signed in.", "Run `keystone open ui` on the box and open the link it prints."),
        "origin_refused" => ("The request did not come from this Keystone page.", "Reload the page from the address Keystone is served on and try again."),
        "desktop_scope_refused" => ("This desktop authorization does not allow that action.", "Ask the role owner for the required desktop scope, or open the full UI."),
        "desktop_grant_limit" => ("Keystone already has as many desktop authorizations as it allows.", "Revoke a desktop authorization you no longer use, then try again."),
        "desktop_grant_name_taken" => ("A desktop permission with this name already exists.", "Choose another name, or revoke the existing permission before creating it again."),
        "deployment_already_running" => ("The targeted instances are recorded as running.", "No start is needed; inspect status, or stop before starting again."),
        "desktop_action_limit" => ("Too many actions from this desktop permission this week.", "Wait for the desktop action limit to reset, or open the full UI."),
        "desktop_storage_unsafe" => ("The desktop credential cannot be stored or read safely here.", "Choose a private directory and file owned by the desktop user."),
        "invalid_request" => ("Keystone did not accept the request.", "Reload the page and try again. If it keeps happening, the UI and the server may be different versions."),
        "unsupported_media_type" => ("Keystone did not accept the request format.", "Reload the page and try again."),
        "identity_conflict" => ("The host’s identity does not match what Keystone has on record.", "Check which machine you are joining, then create a new invitation for it."),
        "host_not_revoked" => ("This host is not revoked, so there is nothing to recover.", "No action is needed."),
        "queue_full" => ("Keystone is busy with other requests.", "Wait a moment and try again."),
        "not_found" => ("That item no longer exists.", "Go back to the list; it may have been deleted."),
        "method_not_allowed" => ("Keystone does not offer that action here.", "Reload the page; the UI and the server may be different versions."),
        "internal" => ("Keystone hit an internal error.", "Try again. If it keeps happening, check the role’s log on the box."),
        "invalid_cursor" => ("The live updates could not resume from where they left off.", "The page reloads the current state by itself."),
        "cursor_expired" => ("The live updates were away too long to catch up.", "The page reloads the current state by itself."),
        "invalid_config" => ("The model’s configuration is not valid.", "Fix the field named in the details and try again."),
        "body_too_large" => ("The request is too large.", "Shorten the configuration and try again."),
        "deadline_exceeded" => ("Keystone did not answer in time.", "The change may already have happened. Check the current state on the host before trying again."),
        "unsupported_capability" => ("This Keystone role or host cannot do that.", "Upgrade the host or the role, then try again."),
        "revision_conflict" => ("The model changed since this page loaded.", "Review the current version and try again."),
        "idempotency_conflict" => ("A different request was already sent with this request’s identity.", "Start the action again from its button."),
        "route_conflict" => ("Another model already uses that name.", "Pick a different name."),
        "runtime_retained" => ("The model’s engine is still being cleaned up.", "Wait until the model shows stopped, then try again."),
        "delete_requires_cleanup" => ("The model is still running or still being stopped.", "Stop the model, or use Stop and delete, and wait until it shows stopped."),
        "reconciliation_required" => ("Keystone is still checking what is running.", "Wait a moment and try again."),
        "checkpoint_digest_pending" => ("Keystone is still checking the model’s files.", "Wait a moment and try again."),
        "checkpoint_mismatch" => ("The model’s files do not match the ones recorded for it.", "Check the model files on the host, or deploy a new version of the model."),
        "checkpoint_unusable" => ("The model’s memory needs, measured from its files, do not fit this configuration.", "Open the details for file-selection guidance, or change the memory limits or placement and save again."),
        "fixed_share_memory_total_changed" => ("The host’s memory capacity changed since this model was deployed.", "Deploy the model again so its memory share uses the current capacity."),
        "model_source_pending" => ("The model is still downloading on its host.", "Wait for the download to finish, then try again."),
        "model_source_failed" => ("The model’s download failed on its host.", "Fix the model source or the host’s download settings, then save the model again."),
        "host_policy_denied" => ("The host’s settings do not allow this.", "Change the host’s settings on the box, or choose another host."),
        "capacity_blocked" => ("There is not enough free memory, GPU or port room on the host.", "Park or stop another model, or use Make room and start."),
        "host_ineligible" => ("No allowed host can run this model right now.", "Check the hosts’ health on the Hosts page, or allow another host."),
        "profile_not_published" => ("No allowed host has the engine this model needs.", "Add that engine on a host from the Engines page, then save the model again."),
        "startup_requires_empty_host" => ("The model’s first start needs the whole host, because its memory use is not measured yet.", "Use Make room and start to switch the other models out."),
        "switch_failed" => ("Making room did not finish, so nothing was started.", "Try again; models that were not switched out keep serving."),
        "still_stopping" => ("A stop is still finishing, and new starts wait for it.", "Wait until the stop finishes, then start again."),
        "lifecycle_conflict" => ("The model’s current state does not allow that action.", "Wait for the model to settle, then try again."),
        "host_not_found" => ("That host is not known to Keystone.", "Go back to the Hosts page; it may have been removed."),
        "deployment_not_found" => ("That model is no longer deployed.", "Go back to Models and refresh the list; it may have been deleted."),
        "forbidden" => ("This engine log was written in debug mode and is never sent off the host.", "Read it on the host itself."),
        "observation_stale" => ("Keystone does not have a current view of this host.", "Check that the host is connected and wait for its details to refresh before starting another change."),
        "snapshot_unavailable" => ("Keystone could not read its current state.", "Wait a moment and try again."),
        "shutting_down" => ("Keystone is shutting down.", "Wait for Keystone to restart and check the current state before trying again."),
        "profile_in_use" => ("A model still uses this engine profile.", "Move or remove the models using this profile before removing it."),
        "profile_exists" => ("An engine profile already uses that name.", "Choose another name, or review the existing profile before changing it."),
        "profile_not_found" => ("That engine profile no longer exists.", "Refresh the engines list and choose an existing profile."),
        "publish_rejected" => ("The running Keystone role did not accept the engine profile.", "Check the host’s engines and configuration before making another change."),
        "confirmation_required" => ("This engine change needs your approval.", "Request a preview, review the command and its effects, then confirm it."),
        "custom_manifest_invalid" => ("The custom engine manifest is not valid.", "Correct the manifest using the details, then request a new preview."),
        "engine_unsupported" => ("This engine installation does not support the requested setup.", "Choose a supported engine installation or change the requested settings."),
        "engine_unavailable_in_release:tensorrt_llm" => ("Keystone removed TensorRT-LLM in 0.3.0.", "Choose a supported profile for the deployment. To remove the old profile, use the command in Details or edit the host document if it was declared there."),
        "host_admin_busy" => ("The host is busy with other configuration changes.", "Wait for those changes to finish, refresh the host’s details, then try again."),
        "reply_too_large" => ("The host’s answer was too large to send.", "Check the host’s configuration and engines directly before repeating a change."),
        "host_capability_missing:host_admin" => ("This host runs an older Keystone that cannot be managed from here.", "Update Keystone on the host and restart it, then try again."),
        "host_upgrade_required" => ("This host runs a Keystone too old to talk to this server.", "Update Keystone on the host and restart it, then try again."),
        "outcome_unknown" => ("The host did not return a confirmed answer, so the change may or may not have happened.", "Check the host’s current configuration and engines before trying again."),
        "confirmation_stale" => ("The host’s details changed after you reviewed the change.", "Request a new preview, review it, and confirm again."),
        "agent_unreachable" => ("Keystone could not reach the role on the host, so the outcome is unknown.", "Check the host’s engines list before trying again."),
}
