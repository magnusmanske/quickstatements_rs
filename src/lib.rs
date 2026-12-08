#[macro_use]
extern crate serde_json;

pub mod archive;
pub mod command_type;
pub mod entity_id;
pub mod error;
pub mod property_value;
pub mod qs_bot;
pub mod qs_command;
pub mod qs_config;
pub mod qs_parser;
pub mod qs_server;
pub mod value;

/// Identifies the tool on every API request, as Wikimedia's
/// [User-Agent policy](https://foundation.wikimedia.org/wiki/Policy:Wikimedia_Foundation_User-Agent_Policy)
/// requires.
///
/// A compliant User-Agent also keeps the tool within the
/// [API rate limits](https://www.mediawiki.org/wiki/Wikimedia_APIs/Rate_limits):
/// requests from Wikimedia Cloud Services are exempt from them, but only with
/// one. With the MediaWiki client's generic default ("Rust mediawiki API"),
/// the bot counted as unidentified: 10 requests per minute and IP, shared with
/// everything else on the same Toolforge host. That throttled batches down to
/// a trickle (HTTP 429, which the client silently retries).
pub const USER_AGENT: &str =
    "QuickStatements/2.0 (https://quickstatements.toolforge.org/; magnusmanske@googlemail.com)";

/// A MediaWiki API client that identifies the tool, see [`USER_AGENT`].
pub async fn new_api(
    url: &str,
) -> Result<wikimisc::mediawiki::api::Api, wikimisc::mediawiki::MediaWikiError> {
    wikimisc::mediawiki::api::Api::new_with_user_agent(url, USER_AGENT).await
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The rate limit exemption for Toolforge depends on this header, so it
    /// must already be on the site info request the client sends first.
    #[tokio::test]
    async fn new_api_identifies_the_tool() {
        let server = MockServer::start().await;
        let siteinfo: serde_json::Value =
            serde_json::from_str(include_str!("../test_data/siteinfo_wikidata.json")).unwrap();
        Mock::given(method("GET"))
            .and(query_param("meta", "siteinfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&siteinfo))
            .mount(&server)
            .await;

        crate::new_api(&format!("{}/w/api.php", server.uri()))
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let user_agent = requests[0]
            .headers
            .get("user-agent")
            .and_then(|value| value.to_str().ok())
            .unwrap();
        assert!(
            user_agent.starts_with(crate::USER_AGENT),
            "{user_agent} does not identify the tool"
        );
    }
}
