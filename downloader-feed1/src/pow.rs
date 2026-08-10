use anyhow::{bail, Context, Result};
use reqwest::blocking::{Client, Response};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Deserialize)]
struct PowChallenge {
    challenge: String,
    verify: String,
    max_number: u64,
    salt: String,
    expire: u64,
    algo: String,
}

#[derive(Debug, Serialize)]
struct PowSolution<'a> {
    number: u64,
    verify: &'a str,
    salt: &'a str,
    expire: u64,
    algo: &'a str,
}

pub fn build_client() -> Result<Client> {
    Client::builder()
        .cookie_store(true)
        .build()
        .context("Failed to build HTTP client")
}

pub fn get_with_pow(client: &Client, url: &str) -> Result<Response> {
    let response = send_get(client, url)?;
    if response.status() != StatusCode::UNAUTHORIZED {
        return Ok(response);
    }

    complete_pow(client, url)?;
    send_get(client, url)
}

fn send_get(client: &Client, url: &str) -> Result<Response> {
    client
        .get(url)
        .send()
        .with_context(|| format!("Failed to send GET request to {url}"))
}

fn complete_pow(client: &Client, url: &str) -> Result<()> {
    let challenge_url = endpoint_url(url, "create_challenge")?;
    let challenge = client
        .get(challenge_url.clone())
        .send()
        .with_context(|| format!("Failed to request PoW challenge from {challenge_url}"))?
        .error_for_status()
        .context("PoW challenge request returned an HTTP error")?
        .json::<PowChallenge>()
        .context("Failed to decode PoW challenge")?;

    let number = solve_pow(&challenge)?;
    let solution = PowSolution {
        number,
        verify: &challenge.verify,
        salt: &challenge.salt,
        expire: challenge.expire,
        algo: &challenge.algo,
    };

    let verify_url = endpoint_url(url, "verify_challenge")?;
    let response = client
        .post(verify_url.clone())
        .json(&solution)
        .send()
        .with_context(|| format!("Failed to submit PoW solution to {verify_url}"))?;

    if !response.status().is_success() {
        bail!(
            "PoW verification failed with HTTP status {}",
            response.status()
        );
    }

    Ok(())
}

fn endpoint_url(url: &str, flag: &str) -> Result<Url> {
    let mut endpoint = Url::parse(url).with_context(|| format!("Invalid feed URL: {url}"))?;
    endpoint.set_fragment(None);

    let query = match endpoint.query() {
        Some(existing) if !existing.is_empty() => format!("{existing}&{flag}"),
        _ => flag.to_string(),
    };
    endpoint.set_query(Some(&query));

    Ok(endpoint)
}

fn solve_pow(challenge: &PowChallenge) -> Result<u64> {
    if challenge.algo != "sha256" {
        bail!("Unsupported PoW algorithm: {}", challenge.algo);
    }

    let expected_hash = hex::decode(&challenge.challenge).context("Invalid PoW challenge hash")?;

    for number in 1..=challenge.max_number {
        let input = format!("{number}{}{}", challenge.salt, challenge.expire);
        let hash = Sha256::digest(input.as_bytes());
        if hash[..] == expected_hash[..] {
            return Ok(number);
        }
    }

    bail!(
        "PoW solution was not found within {} attempts",
        challenge.max_number
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn challenge_for(number: u64, max_number: u64) -> PowChallenge {
        let salt = "test-salt";
        let expire = 1_800_000_000;
        let input = format!("{number}{salt}{expire}");

        PowChallenge {
            challenge: hex::encode(Sha256::digest(input.as_bytes())),
            verify: "verify-token".to_string(),
            max_number,
            salt: salt.to_string(),
            expire,
            algo: "sha256".to_string(),
        }
    }

    #[test]
    fn finds_valid_solution() {
        let challenge = challenge_for(42, 100);

        assert_eq!(solve_pow(&challenge).unwrap(), 42);
    }

    #[test]
    fn reports_missing_solution() {
        let challenge = challenge_for(42, 41);

        let error = solve_pow(&challenge).unwrap_err();
        assert!(error.to_string().contains("was not found"));
    }

    #[test]
    fn rejects_unsupported_algorithm() {
        let mut challenge = challenge_for(1, 1);
        challenge.algo = "sha512".to_string();

        let error = solve_pow(&challenge).unwrap_err();
        assert!(error.to_string().contains("Unsupported PoW algorithm"));
    }
}
