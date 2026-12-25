//! The OpenID Connect client: discovery, the code exchange, and the ID token.

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use url::Url;

use crate::error::{Context, Result, bail};

pub struct Provider {
    http: reqwest::Client,
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    endpoints: Discovery,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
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
        let http =
            reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build()?;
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
        let keys = self.http.get(self.endpoints.jwks_uri.clone()).send().await?;
        let claims = self.verify(&token, &keys.error_for_status()?.json().await?)?;
        if nonce.is_empty() || claims.nonce != nonce {
            bail!("the ID token belongs to another login");
        }
        Ok(claims)
    }

    fn verify(&self, token: &str, keys: &JwkSet) -> Result<Claims> {
        let header = decode_header(token)?;
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.client_id]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        let mut failure = None;
        for key in &keys.keys {
            if header.kid.is_some() && header.kid != key.common.key_id {
                continue;
            }
            match DecodingKey::from_jwk(key).and_then(|key| decode(token, &key, &validation)) {
                Ok(token) => return Ok(token.claims),
                Err(error) => failure = Some(error),
            }
        }
        match failure {
            Some(error) => Err(error).context("the ID token did not verify"),
            None => bail!("no key of the provider signed the ID token"),
        }
    }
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
