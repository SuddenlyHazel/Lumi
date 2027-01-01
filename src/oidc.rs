//! Authorization code flow for the studio. Provider credentials, tokens and
//! PKCE verifiers stay on the host. Only the verified profile leaves this module.
use anyhow::{Context, Result, anyhow, ensure};
use openidconnect::{
    AccessTokenHash, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointMaybeSet,
    EndpointNotSet, EndpointSet, IssuerUrl, Nonce, OAuth2TokenResponse, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
    core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata, CoreTokenResponse},
    reqwest,
    url::Url,
};
use sha2::{Digest, Sha256};
use std::time::Duration;

type Client = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

#[derive(Clone)]
pub struct Oidc {
    client: Client,
    http: reqwest::Client,
}

pub struct Login {
    pub url: String,
    pub state: String,
    pub pending: Pending,
}

/// The host stores this against the initiating browser and consumes it once.
pub struct Pending {
    nonce: Nonce,
    verifier: PkceCodeVerifier,
}

/// Public profile returned by the studio session endpoint.
#[derive(Clone, serde::Serialize)]
pub struct Identity {
    pub id: String,
    pub name: String,
    pub username: Option<String>,
    pub email: Option<String>,
}

fn valid_url(url: &Url) -> bool {
    url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
}

impl Oidc {
    pub async fn discover(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        callback: &str,
    ) -> Result<Self> {
        ensure!(
            !client_id.trim().is_empty() && !client_secret.trim().is_empty(),
            "Configure a client ID and secret for sign-in."
        );
        let issuer = IssuerUrl::new(issuer.to_owned()).context("Invalid sign-in issuer.")?;
        let url = issuer.url();
        let local_test =
            cfg!(debug_assertions) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
        ensure!(
            valid_url(url) && (url.scheme() == "https" || local_test),
            "Configure an HTTPS sign-in issuer."
        );
        let callback =
            RedirectUrl::new(callback.to_owned()).context("Invalid sign-in callback.")?;
        let redirect = callback.url();
        ensure!(
            valid_url(redirect)
                && redirect.path() == "/auth/callback"
                && (redirect.scheme() == "https"
                    || (redirect.scheme() == "http"
                        && matches!(redirect.host_str(), Some("127.0.0.1" | "localhost")))),
            "Use an HTTPS or loopback sign-in callback."
        );
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(!local_test)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .context("Could not set up the sign-in connection.")?;
        let metadata = CoreProviderMetadata::discover_async(issuer, &http)
            .await
            .map_err(|_| anyhow!("Could not load the sign-in provider configuration and keys."))?;
        let origin = metadata.issuer().url().origin();
        let token = metadata
            .token_endpoint()
            .context("Missing token endpoint.")?;
        ensure!(
            metadata.authorization_endpoint().url().origin() == origin
                && token.url().origin() == origin,
            "Sign-in and token endpoints must match the configured issuer origin."
        );
        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new(client_id.to_owned()),
            Some(ClientSecret::new(client_secret.to_owned())),
        )
        .set_redirect_uri(callback);
        Ok(Self { client, http })
    }

    pub fn begin(&self) -> Login {
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, state, nonce) = self
            .client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .add_scope(Scope::new("profile".into()))
            .add_scope(Scope::new("email".into()))
            .set_pkce_challenge(challenge)
            .url();
        Login {
            url: url.into(),
            state: state.secret().to_owned(),
            pending: Pending { nonce, verifier },
        }
    }

    pub async fn finish(&self, code: String, pending: Pending) -> Result<Identity> {
        let tokens = self
            .client
            .exchange_code(AuthorizationCode::new(code))
            .context("Missing token endpoint.")?
            .set_pkce_verifier(pending.verifier)
            .request_async(&self.http)
            .await
            // OAuth errors can contain provider response bodies.
            .map_err(|_| anyhow!("Could not exchange the sign-in code."))?;
        self.identity(&tokens, &pending.nonce)
    }

    fn identity(&self, tokens: &CoreTokenResponse, nonce: &Nonce) -> Result<Identity> {
        let token = tokens.id_token().context("Missing identity token.")?;
        let verifier = self.client.id_token_verifier();
        let claims = token
            .claims(&verifier, nonce)
            .map_err(|_| anyhow!("The sign-in token did not pass verification."))?;
        ensure!(
            claims
                .authorized_party()
                .is_none_or(|p| p == self.client.client_id()),
            "The sign-in token belongs to a different client."
        );
        if let Some(expected) = claims.access_token_hash() {
            let actual = AccessTokenHash::from_token(
                tokens.access_token(),
                token.signing_alg()?,
                token.signing_key(&verifier)?,
            )?;
            ensure!(actual == *expected, "Invalid access token.");
        }

        // Names and email addresses can change or be reassigned. The issuer
        // and subject together identify the same account on subsequent visits.
        let sub = claims.subject().as_str();
        ensure!(!sub.trim().is_empty(), "Missing user ID.");
        let digest = Sha256::new()
            .chain_update(claims.issuer().as_bytes())
            .chain_update([0])
            .chain_update(sub.as_bytes())
            .finalize();
        let username = claims
            .preferred_username()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty());
        let name = claims
            .name()
            .and_then(|v| v.get(None))
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .or(username)
            .unwrap_or("Lumi user");
        Ok(Identity {
            id: format!("oidc-{}", hex::encode(digest)),
            name: name.to_owned(),
            username: username.map(str::to_owned),
            email: claims
                .email()
                .filter(|_| claims.email_verified() == Some(true))
                .map(|v| v.as_str().to_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidconnect::{
        AccessToken, EmptyExtraTokenFields,
        core::{
            CoreHmacKey, CoreIdToken, CoreIdTokenFields, CoreJwsSigningAlgorithm, CoreTokenType,
        },
    };
    use serde_json::{Value, json};
    use std::time::{SystemTime, UNIX_EPOCH};

    const ISSUER: &str = "https://identity.example/application/o/lumi/";
    const KEY: &str = "test signing secret for this client only";

    fn provider(issuer: &str) -> Result<Oidc> {
        let metadata: CoreProviderMetadata = serde_json::from_value(json!({
            "issuer": issuer, "authorization_endpoint": "https://identity.example/authorize/",
            "token_endpoint": "https://identity.example/token/",
            "jwks_uri": "https://identity.example/jwks/",
            "response_types_supported": ["code"], "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["HS256"]
        }))?;
        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new("lumi".into()),
            Some(ClientSecret::new(KEY.into())),
        )
        .set_redirect_uri(RedirectUrl::new(
            "http://localhost:7842/auth/callback".into(),
        )?);
        Ok(Oidc {
            client,
            http: reqwest::Client::new(),
        })
    }

    fn tokens(claims: Value, key: &str) -> Result<CoreTokenResponse> {
        let token = CoreIdToken::new(
            serde_json::from_value(claims)?,
            &CoreHmacKey::new(key),
            CoreJwsSigningAlgorithm::HmacSha256,
            None,
            None,
        )?;
        Ok(CoreTokenResponse::new(
            AccessToken::new("test".into()),
            CoreTokenType::Bearer,
            CoreIdTokenFields::new(Some(token), EmptyExtraTokenFields {}),
        ))
    }

    #[test]
    fn each_login_has_its_own_browser_state_nonce_and_verifier() -> Result<()> {
        let oidc = provider(ISSUER)?;
        let login = oidc.begin();
        let url = Url::parse(&login.url)?;
        let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["state"], login.state);
        assert_eq!(params["nonce"], login.pending.nonce.secret().as_str());
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(
            params["code_challenge"],
            PkceCodeChallenge::from_code_verifier_sha256(&login.pending.verifier).as_str()
        );
        assert!(!params.contains_key("code_verifier"));
        let next = oidc.begin();
        assert_ne!(login.state, next.state);
        assert_ne!(login.pending.nonce.secret(), next.pending.nonce.secret());
        assert_ne!(
            login.pending.verifier.secret(),
            next.pending.verifier.secret()
        );
        Ok(())
    }

    #[test]
    fn only_valid_tokens_identify_a_user_and_profile_changes_keep_the_same_id() -> Result<()> {
        let oidc = provider(ISSUER)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let nonce = Nonce::new("login".into());
        let mut claims = json!({
            "iss": ISSUER, "sub": "123", "aud": "lumi", "exp": now+60, "iat": now,
            "nonce": "login", "name": "Ada", "preferred_username": "ada",
            "email": "ada@example.org", "email_verified": true
        });
        let original = oidc.identity(&tokens(claims.clone(), KEY)?, &nonce)?;
        assert_eq!(
            json!(original),
            json!({
                "id": original.id, "name": "Ada", "username": "ada", "email": "ada@example.org"
            })
        );
        assert!(
            oidc.identity(&tokens(claims.clone(), "wrong")?, &nonce)
                .is_err()
        );
        for (field, wrong) in [
            ("aud", json!("other")),
            ("azp", json!("other")),
            ("nonce", json!("another login")),
            ("iss", json!("https://other.example/")),
            ("exp", json!(now - 1)),
            ("sub", json!("")),
        ] {
            let mut invalid = claims.clone();
            invalid[field] = wrong;
            assert!(
                oidc.identity(&tokens(invalid, KEY)?, &nonce).is_err(),
                "{field}"
            );
        }
        claims["name"] = json!("Updated");
        claims["email_verified"] = json!(false);
        let changed = oidc.identity(&tokens(claims.clone(), KEY)?, &nonce)?;
        assert_eq!(original.id, changed.id);
        assert!(changed.email.is_none());
        let issuer = "https://identity.example/application/o/second/";
        claims["iss"] = json!(issuer);
        let other = provider(issuer)?.identity(&tokens(claims, KEY)?, &nonce)?;
        assert_ne!(original.id, other.id);
        Ok(())
    }
}
