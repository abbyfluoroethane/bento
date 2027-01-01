//! The OpenID Connect client: discovery, the code exchange, and the ID token.

use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::{hmac, signature};
use serde::Deserialize;
use tokio::sync::RwLock;
use url::Url;

use crate::error::{Context, Result, bail};
use crate::types::Time;

const JWKS_TTL: Duration = Duration::from_secs(3600);
const CLOCK_LEEWAY: i64 = 60;

pub struct Provider {
    http: reqwest::Client,
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    endpoints: Discovery,
    jwks: RwLock<Option<(JwkSet, Instant)>>,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
}

#[derive(Clone, Deserialize)]
struct JwkSet {
    keys: Vec<Jwk>,
}

#[derive(Clone, Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    crv: Option<String>,
    n: Option<String>,
    e: Option<String>,
    x: Option<String>,
    y: Option<String>,
    k: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    fn contains(&self, want: &str) -> bool {
        let all = match self {
            Self::One(one) => std::slice::from_ref(one),
            Self::Many(many) => many,
        };
        all.iter().any(|item| item == want)
    }
}

/// Who signed in.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Claims {
    pub sub: String,
    pub email: String,
    preferred_username: String,
    name: String,
    nonce: String,
    iss: Option<String>,
    aud: Option<Audience>,
    exp: Option<i64>,
    nbf: Option<i64>,
}

#[derive(Deserialize)]
struct Tokens {
    id_token: Option<String>,
}

impl Provider {
    pub async fn discover(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        redirect_uri: String,
    ) -> Result<Self> {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build()?;
        let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
        let endpoints: Discovery = http.get(url).send().await?.error_for_status()?.json().await?;
        if endpoints.issuer != issuer {
            bail!("the provider calls itself {:?}, the configuration {issuer:?}", endpoints.issuer);
        }
        Ok(Self {
            http,
            issuer: issuer.to_owned(),
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            redirect_uri,
            endpoints,
            jwks: RwLock::new(None),
        })
    }

    /// Where to send the browser. A silent login never shows a page: it
    /// answers at once with a code or an error.
    pub fn login_url(&self, state: &str, nonce: &str, silent: bool) -> String {
        let mut url = self.endpoints.authorization_endpoint.clone();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", "openid profile email")
            .append_pair("state", state)
            .append_pair("nonce", nonce);
        if silent {
            url.query_pairs_mut().append_pair("prompt", "none");
        }
        url.into()
    }

    /// Redeems a code and verifies the ID token it returns.
    pub async fn redeem(&self, code: &str, nonce: &str) -> Result<Claims> {
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &*self.redirect_uri),
        ];
        // Providers differ in where they want the client's secret.
        let post = |form: &[(&str, &str)]| {
            let body =
                url::form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
            self.http
                .post(self.endpoints.token_endpoint.clone())
                .header("content-type", "application/x-www-form-urlencoded")
                .body(body)
        };
        let mut response =
            post(&form).basic_auth(&self.client_id, Some(&self.client_secret)).send().await?;
        if response.status().is_client_error() {
            form.push(("client_id", &self.client_id));
            form.push(("client_secret", &self.client_secret));
            response = post(&form).send().await?;
        }
        let tokens: Tokens = response.error_for_status()?.json().await?;
        let token = tokens.id_token.context("the provider sent no id_token")?;
        // The cached keys may be old, so a token they refuse gets fresh ones.
        let cached = self.cached_jwks().await.and_then(|keys| self.verify(&token, &keys).ok());
        let claims = match cached {
            Some(claims) => claims,
            None => self.verify(&token, &self.fetch_jwks().await?)?,
        };
        if nonce.is_empty() || claims.nonce != nonce {
            bail!("the ID token belongs to another login");
        }
        Ok(claims)
    }

    async fn cached_jwks(&self) -> Option<JwkSet> {
        let guard = self.jwks.read().await;
        guard.as_ref().filter(|(_, at)| at.elapsed() < JWKS_TTL).map(|(keys, _)| keys.clone())
    }

    async fn fetch_jwks(&self) -> Result<JwkSet> {
        let response = self.http.get(self.endpoints.jwks_uri.clone()).send().await?;
        let keys: JwkSet = response.error_for_status()?.json().await?;
        *self.jwks.write().await = Some((keys.clone(), Instant::now()));
        Ok(keys)
    }

    fn verify(&self, token: &str, keys: &JwkSet) -> Result<Claims> {
        let (signing_input, sig_b64) = token.rsplit_once('.').context("malformed ID token")?;
        let (hdr_b64, payload_b64) = signing_input.split_once('.').context("malformed ID token")?;
        let header: JwtHeader = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(hdr_b64)?)?;
        let sig = URL_SAFE_NO_PAD.decode(sig_b64)?;

        let named = |key: &&Jwk| header.kid.is_none() || header.kid == key.kid;
        let mut candidates = keys.keys.iter().filter(named).peekable();
        if candidates.peek().is_none() {
            bail!("no key of the provider signed the ID token");
        }
        if !candidates.any(|key| verify_jws(&header.alg, key, signing_input.as_bytes(), &sig)) {
            bail!("the ID token did not verify");
        }

        let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload_b64)?)?;
        let now = Time::now().0.unix_timestamp();
        let exp = claims.exp.context("the ID token has no exp claim")?;
        if now > exp.saturating_add(CLOCK_LEEWAY) {
            bail!("the ID token has expired");
        }
        if let Some(nbf) = claims.nbf
            && now < nbf.saturating_sub(CLOCK_LEEWAY)
        {
            bail!("the ID token is not valid yet");
        }
        if claims.iss.as_deref() != Some(self.issuer.as_str()) {
            bail!("the ID token issuer does not match");
        }
        if !claims.aud.as_ref().is_some_and(|aud| aud.contains(&self.client_id)) {
            bail!("the ID token audience does not match");
        }
        Ok(claims)
    }
}

fn verify_jws(alg: &str, key: &Jwk, message: &[u8], sig: &[u8]) -> bool {
    use signature::{RsaParameters, RsaPublicKeyComponents, UnparsedPublicKey};
    let b64 = |part: &Option<String>| URL_SAFE_NO_PAD.decode(part.as_deref()?).ok();
    let rsa = |params: &RsaParameters| {
        let key = RsaPublicKeyComponents { n: b64(&key.n)?, e: b64(&key.e)? };
        Some(key.verify(params, message, sig).is_ok())
    };
    let ec = |params: &'static signature::EcdsaVerificationAlgorithm, length: usize| {
        let (x, y) = (b64(&key.x)?, b64(&key.y)?);
        let point = UnparsedPublicKey::new(params, [&[4][..], &x, &y].concat());
        Some(x.len() == length && y.len() == length && point.verify(message, sig).is_ok())
    };
    let mac = |algorithm: hmac::Algorithm| {
        let secret = hmac::Key::new(algorithm, &b64(&key.k)?);
        Some(hmac::verify(&secret, message, sig).is_ok())
    };
    let verified = match (alg, key.kty.as_str(), key.crv.as_deref()) {
        ("RS256", "RSA", _) => rsa(&signature::RSA_PKCS1_2048_8192_SHA256),
        ("RS384", "RSA", _) => rsa(&signature::RSA_PKCS1_2048_8192_SHA384),
        ("RS512", "RSA", _) => rsa(&signature::RSA_PKCS1_2048_8192_SHA512),
        ("PS256", "RSA", _) => rsa(&signature::RSA_PSS_2048_8192_SHA256),
        ("PS384", "RSA", _) => rsa(&signature::RSA_PSS_2048_8192_SHA384),
        ("PS512", "RSA", _) => rsa(&signature::RSA_PSS_2048_8192_SHA512),
        ("ES256", "EC", Some("P-256")) => ec(&signature::ECDSA_P256_SHA256_FIXED, 32),
        ("ES384", "EC", Some("P-384")) => ec(&signature::ECDSA_P384_SHA384_FIXED, 48),
        ("EdDSA", "OKP", Some("Ed25519")) => b64(&key.x)
            .map(|x| UnparsedPublicKey::new(&signature::ED25519, x).verify(message, sig).is_ok()),
        ("HS256", "oct", _) => mac(hmac::HMAC_SHA256),
        ("HS384", "oct", _) => mac(hmac::HMAC_SHA384),
        ("HS512", "oct", _) => mac(hmac::HMAC_SHA512),
        _ => None,
    };
    verified == Some(true)
}

impl Claims {
    /// A user name out of whatever the provider knows. It is safe in a host
    /// name and leaves room for a number.
    pub fn user_name(&self) -> String {
        let email = self.email.split('@').next().unwrap_or_default();
        [&*self.preferred_username, email, &*self.name]
            .into_iter()
            .map(|text| {
                let words = text.to_ascii_lowercase();
                let words =
                    words.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty());
                let name: String = words.collect::<Vec<_>>().join("-").chars().take(28).collect();
                name.trim_end_matches('-').to_owned()
            })
            .find(|name| !name.is_empty())
            .unwrap_or_else(|| "user".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names_are_labels_from_the_best_claim() {
        let claims = |preferred: &str, email: &str, name: &str| Claims {
            preferred_username: preferred.into(),
            email: email.into(),
            name: name.into(),
            ..Claims::default()
        };
        assert_eq!(claims("Ada.Lovelace", "x@y", "").user_name(), "ada-lovelace");
        assert_eq!(claims("", "grace_h@navy.mil", "").user_name(), "grace-h");
        assert_eq!(claims("--", "", "Zoë K").user_name(), "zo-k");
        assert_eq!(claims("", "", "").user_name(), "user");
        assert_eq!(claims(&"a".repeat(40), "", "").user_name().len(), 28);
    }
}
