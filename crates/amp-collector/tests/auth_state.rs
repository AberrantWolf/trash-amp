use amp_collector::{
    Adapter, ConnectionKey, ConnectionState, EnrolledCredential, NativeCredentialStorage, ids,
};
use collector_client::{ConnectionTrust, Pairing};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct MemorySecrets(Mutex<HashMap<ConnectionKey, EnrolledCredential>>);

impl NativeCredentialStorage for MemorySecrets {
    fn save(&self, value: &EnrolledCredential) -> ids::Result<()> {
        let key = ConnectionKey {
            server_id: value.server_id,
            user_id: value.user_id.ok_or(ids::Error::Unauthenticated)?,
        };
        self.0.lock().unwrap().insert(key, value.clone());
        Ok(())
    }
    fn load(&self, key: ConnectionKey) -> ids::Result<Option<EnrolledCredential>> {
        Ok(self.0.lock().unwrap().get(&key).cloned())
    }
    fn remove(&self, key: ConnectionKey) -> ids::Result<()> {
        self.0.lock().unwrap().remove(&key);
        Ok(())
    }
    fn load_legacy(&self, _: ids::ServerId) -> ids::Result<Option<EnrolledCredential>> {
        Ok(None)
    }
    fn remove_legacy(&self, _: ids::ServerId) -> ids::Result<()> {
        Ok(())
    }
}

fn sample_credential(
    expires_at: chrono::DateTime<chrono::Utc>,
    trust: ConnectionTrust,
) -> EnrolledCredential {
    let server_id = ids::ServerId::new();
    EnrolledCredential {
        user_id: Some(ids::UserId::new()),
        username: "scott".into(),
        display_name: "Scott".into(),
        server_id,
        credential_id: ids::NativeCredentialId::new(),
        credential: "secret-token".into(),
        expires_at,
        pairing: Pairing {
            server_id,
            certificate_sha256: "abc123".into(),
            certificate_pem: "-----BEGIN CERTIFICATE-----\ntest\n-----END CERTIFICATE-----".into(),
            endpoints: vec![],
        },
        trust,
    }
}

#[test]
fn expired_credential_reports_auth_expired_without_network() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecrets::default());
    let adapter = Adapter::with_credentials(dir.path(), secrets).unwrap();
    let credential = sample_credential(
        chrono::Utc::now() - chrono::Duration::seconds(60),
        ConnectionTrust::SystemHttps,
    );
    let key = adapter
        .save_connection(&credential, "https://collector.example:8443".into())
        .unwrap();

    assert_eq!(
        adapter.connection_status(key),
        (ConnectionState::AuthExpired, Some(0))
    );
    assert_eq!(adapter.connection_state(key), ConnectionState::AuthExpired);
}

#[test]
fn reconnect_target_preserves_endpoint_and_pinned_trust() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecrets::default());
    let adapter = Adapter::with_credentials(dir.path(), secrets).unwrap();

    let public_cred = sample_credential(
        chrono::Utc::now() - chrono::Duration::hours(1),
        ConnectionTrust::SystemHttps,
    );
    let public_key = adapter
        .save_connection(&public_cred, "https://music.example".into())
        .unwrap();
    let (url, trust) = adapter.reconnect_target(public_key).unwrap();
    assert_eq!(url.to_string(), "https://music.example/");
    assert!(trust.is_none());

    let lan_cred = sample_credential(
        chrono::Utc::now() - chrono::Duration::hours(1),
        ConnectionTrust::PinnedCertificate,
    );
    let lan_key = adapter
        .save_connection(&lan_cred, "https://collector.lan:8443".into())
        .unwrap();
    let (url, trust) = adapter.reconnect_target(lan_key).unwrap();
    assert_eq!(url.to_string(), "https://collector.lan:8443/");
    let pairing: Pairing = serde_json::from_str(&trust.expect("pinned pairing JSON")).unwrap();
    assert_eq!(pairing.server_id, lan_cred.server_id);
    assert_eq!(pairing.certificate_sha256, "abc123");
}

#[tokio::test]
async fn renew_if_needed_skips_fresh_credentials_and_adopts_storage_updates() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecrets::default());
    let adapter = Adapter::with_credentials(dir.path(), secrets.clone()).unwrap();

    let fresh = sample_credential(
        chrono::Utc::now() + chrono::Duration::days(25),
        ConnectionTrust::SystemHttps,
    );
    let fresh_key = adapter
        .save_connection(&fresh, "https://fresh.example".into())
        .unwrap();
    let fresh_client = adapter.client(fresh_key).unwrap();
    assert!(
        !adapter
            .renew_if_needed(fresh_key, &fresh_client)
            .await
            .unwrap()
    );

    // Simulate a credential within the 14-day renewal window that another worker
    // has already rotated in storage: renew_if_needed should adopt the stored
    // credential and skip a duplicate network request.
    let expiring = sample_credential(
        chrono::Utc::now() + chrono::Duration::days(5),
        ConnectionTrust::SystemHttps,
    );
    let key = adapter
        .save_connection(&expiring, "https://expiring.example".into())
        .unwrap();
    let stale_client = adapter.client(key).unwrap();
    let mut rotated = expiring.clone();
    rotated.credential = "rotated-secret".into();
    rotated.expires_at = chrono::Utc::now() + chrono::Duration::days(30);
    secrets.save(&rotated).unwrap();

    assert!(!adapter.renew_if_needed(key, &stale_client).await.unwrap());
    assert_eq!(stale_client.credential().credential, "rotated-secret");
    assert_eq!(stale_client.credential().expires_at, rotated.expires_at);
}
