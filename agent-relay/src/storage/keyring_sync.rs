use anyhow::Result;
use keyring::Entry;

pub struct KeyringSync;

impl KeyringSync {
    pub fn build_stored_token_payload(
        email: &str,
        access_token: &str,
        refresh_token: &str,
        expires_at_rfc3339: &str,
    ) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "token": {
                "access_token": access_token,
                "token_type": "Bearer",
                "refresh_token": refresh_token,
                "expiry": expires_at_rfc3339
            },
            "auth_method": "consumer"
        });
        let trimmed_email = email.trim();
        if !trimmed_email.is_empty() {
            payload["id_token_email"] = serde_json::Value::String(trimmed_email.to_string());
        }
        payload
    }

    pub fn inject_keyring_credential(
        email: &str,
        access_token: &str,
        refresh_token: &str,
        expires_at_rfc3339: &str,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
                if let Some(runtime_dir) = dirs::runtime_dir() {
                    let bus_path = runtime_dir.join("bus");
                    if bus_path.exists() {
                        std::env::set_var(
                            "DBUS_SESSION_BUS_ADDRESS",
                            format!("unix:path={}", bus_path.display()),
                        );
                    }
                }
            }
        }

        let entry = Entry::new("gemini", "antigravity")?;
        let payload = Self::build_stored_token_payload(
            email,
            access_token,
            refresh_token,
            expires_at_rfc3339,
        )
        .to_string();

        match entry.set_password(&payload) {
            Ok(_) => {
                tracing::info!(
                    "[Keyring Sync] Successfully updated OS keyring (service: gemini, user: antigravity)"
                );
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    "[Keyring Sync] Failed to update OS keyring (service: gemini, user: antigravity): {e}"
                );
                Err(anyhow::anyhow!("Keyring set_password failed: {e}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_stored_token_payload_includes_email() {
        let payload = KeyringSync::build_stored_token_payload(
            "user@example.com",
            "test_access",
            "test_refresh",
            "2026-09-13T00:00:00Z",
        );
        assert_eq!(payload["auth_method"], "consumer");
        assert_eq!(payload["id_token_email"], "user@example.com");
        assert_eq!(payload["token"]["access_token"], "test_access");
        assert_eq!(payload["token"]["refresh_token"], "test_refresh");
        assert_eq!(payload["token"]["token_type"], "Bearer");
        assert_eq!(payload["token"]["expiry"], "2026-09-13T00:00:00Z");

        let blank_email_payload = KeyringSync::build_stored_token_payload(
            "   ",
            "test_access",
            "test_refresh",
            "2026-09-13T00:00:00Z",
        );
        assert!(blank_email_payload.get("id_token_email").is_none());
    }

    #[test]
    fn test_inject_keyring() {
        let res = KeyringSync::inject_keyring_credential(
            "test@example.com",
            "test_access",
            "test_refresh",
            "2026-09-13T00:00:00Z",
        );
        assert!(res.is_ok());
    }
}
