use crate::error::{QsError, QsResult};
use crate::qs_command::{LastEntityState, QuickStatementsCommand};
use crate::qs_config::QuickStatements;
use crate::qs_parser::COMMONS_API;
use log;
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use wikimisc::wikibase;

/// A failing command never stops its batch — it is marked ERROR and the batch
/// moves on. Runs of consecutive failures (which suggest a systemic problem,
/// e.g. revoked OAuth) are logged every this many commands.
const CONSECUTIVE_COMMAND_ERROR_WARN_EVERY: u32 = 5;

/// Adaptive edit pacing: run at full speed while the API is happy, back off on
/// pushback (rate limit / throttle / lag), and decay back to full speed on
/// success. Backoff doubles from the minimum up to the maximum; each successful
/// edit halves the delay again, down to the configured `edit_delay_ms` floor.
/// Per-user rate limits are enforced server-side and deliberately not raised
/// here: the user shares their edit budget with their own manual edits.
const THROTTLE_BACKOFF_MIN_MS: u64 = 5_000;
const THROTTLE_BACKOFF_MAX_MS: u64 = 60_000;

/// MediaWiki `maxlag` retry limit for write requests. Lag is transient, so
/// allow many attempts before giving up; otherwise a lag spike fails the
/// batch with "[MAXLAG]". Shared by the background bot and the
/// browser-driven single-command runner.
pub const MAXLAG_RETRY_ATTEMPTS: u64 = 1000;

#[derive(Debug, Clone)]
pub struct QuickStatementsBot {
    batch_id: Option<i64>,
    user_id: i64,
    config: Arc<QuickStatements>,
    mw_api: Option<wikimisc::mediawiki::api::Api>,
    pub entities: wikibase::entity_container::EntityContainer,
    last_state: LastEntityState,
    current_entity_id: Option<String>,
    current_property_id: Option<String>,
    /// Current adaptive delay between edits; see THROTTLE_BACKOFF_* above.
    adaptive_delay_ms: u64,
    /// Floor for the adaptive delay, from the `edit_delay_ms` config key.
    min_delay_ms: u64,
    entity_revision: VecDeque<(String, usize)>,
    consecutive_command_errors: u32,
    /// The CSRF token, fetched once per batch (see `edit_token`)
    edit_token: Option<String>,
}

impl QuickStatementsBot {
    pub fn new(config: Arc<QuickStatements>, batch_id: Option<i64>, user_id: i64) -> Self {
        let min_delay_ms = config.edit_delay_ms().unwrap_or(0);
        Self {
            batch_id,
            user_id,
            config,
            mw_api: None,
            entities: wikibase::entity_container::EntityContainer::new(),
            last_state: LastEntityState::default(),
            current_entity_id: None,
            current_property_id: None,
            adaptive_delay_ms: min_delay_ms,
            min_delay_ms,
            entity_revision: VecDeque::new(),
            consecutive_command_errors: 0,
            edit_token: None,
        }
    }

    /// API pushback: double the adaptive delay (starting at the minimum
    /// backoff) and return it as the pre-retry sleep in milliseconds.
    /// `reason` (`maxlag` or `throttle`) labels the backoff metric.
    fn bump_backoff(&mut self, reason: &'static str) -> u64 {
        wikimisc::metrics::counter!("qs_backoffs_total", "reason" => reason).increment(1);
        self.adaptive_delay_ms =
            (self.adaptive_delay_ms * 2).clamp(THROTTLE_BACKOFF_MIN_MS, THROTTLE_BACKOFF_MAX_MS);
        self.adaptive_delay_ms
    }

    /// Successful edit: decay the adaptive delay back towards the floor.
    fn decay_delay(&mut self) {
        self.adaptive_delay_ms = (self.adaptive_delay_ms / 2).max(self.min_delay_ms);
    }

    pub async fn start(&mut self) -> QsResult<()> {
        let Some(batch_id) = self.batch_id else {
            return Err(QsError::NoBatchId);
        };
        let config = self.config.clone();
        // A restarted archived batch needs its commands back first
        if let Some(archive) = config.archive() {
            archive.restore_batch(&config, batch_id).await?;
        }
        config
            .restart_batch(batch_id)
            .await
            .ok_or(QsError::CannotRestartBatch(batch_id))?;
        // restart_batch only touches INIT/RUN batches; if the user stopped
        // the batch in the meantime, its status is unchanged and we bail out.
        config.check_batch_not_stopped(batch_id).await?;
        self.last_state = config.get_last_state_from_batch(batch_id).await;
        match config.get_api_url(batch_id).await {
            Some(url) => {
                let mut mw_api = crate::new_api(url).await?;
                // Edit pacing is done adaptively by this bot (see
                // THROTTLE_BACKOFF_*), not with a fixed delay in the API layer.
                mw_api.set_edit_delay(None);
                mw_api.set_maxlag(config.maxlag_s());
                mw_api.set_max_retry_attempts(MAXLAG_RETRY_ATTEMPTS);
                config.set_bot_api_auth(&mut mw_api, batch_id).await?;
                self.mw_api = Some(mw_api);
            }
            None => return Err(QsError::NoApiInfo(batch_id)),
        }

        config.set_batch_running(batch_id, self.user_id).await;
        Ok(())
    }

    pub fn batch_id(&self) -> Option<i64> {
        self.batch_id
    }

    /// Gives up on this batch after repeated transient failures: frees its slot
    /// and puts it back in the queue, so it will be picked up again later.
    pub async fn release_batch(&self, message: &str) {
        if let Some(batch_id) = self.batch_id {
            let _ = self
                .config
                .set_batch_status("INIT", message, batch_id, self.user_id)
                .await;
        }
    }

    pub fn set_mw_api(&mut self, mw_api: wikimisc::mediawiki::api::Api) {
        self.mw_api = Some(mw_api);
    }

    pub fn set_last_state(&mut self, state: LastEntityState) {
        self.last_state = state;
    }

    pub fn last_state(&self) -> &LastEntityState {
        &self.last_state
    }

    /// Execute a command for debugging: prepare params, call the API, and return
    /// both the request params and the full API response (or error).
    pub async fn debug_command(
        &mut self,
        command: &mut QuickStatementsCommand,
    ) -> QsResult<(HashMap<String, String>, Value)> {
        command
            .insert_last_item_into_sources_and_qualifiers(&self.last_state)
            .map_err(QsError::InvalidCommand)?;
        let main_item = self.prepare_to_execute(command).await?;
        let action = command
            .action_to_execute(&main_item)
            .map_err(QsError::InvalidCommand)?;

        if !action["already_done"].is_null() {
            return Err(QsError::AlreadyDone);
        }

        let mut params: HashMap<String, String> = HashMap::new();
        let action = action
            .as_object()
            .ok_or_else(|| QsError::InvalidCommand("Action is not a JSON object".into()))?;
        for (k, v) in action {
            let value = v.as_str().ok_or_else(|| QsError::InvalidApiParam {
                name: k.clone(),
                value: v.to_string(),
            })?;
            params.insert(k.clone(), value.to_string());
        }
        self.add_summary(&mut params, command);
        params.insert("bot".to_string(), "1".to_string());

        // Actually execute the API call
        let mut mw_api = self.mw_api.to_owned().ok_or(QsError::NoMwApi)?;
        let token = self.edit_token(&mut mw_api).await?;
        params.insert("token".to_string(), token);

        let response = match mw_api.post_query_api_json_mut(&params).await {
            Ok(json) => json,
            Err(e) => {
                // Return the error as a JSON value so the caller can still see the params
                serde_json::json!({"_error": format!("{:?}", e)})
            }
        };

        // Don't put the token in the debug output
        params.remove("token");

        Ok((params, response))
    }

    fn log(&self, msg: String) {
        if self.config.verbose() {
            match self.batch_id {
                Some(id) => log::info!("Batch #{}: {}", id, msg),
                None => log::info!("No batch ID: {}", msg),
            }
        }
    }

    /// Returns `Ok(true)` when a command was executed, `Ok(false)` when the batch is done,
    /// or `Err` for transient failures (caller should retry).
    pub async fn run(&mut self) -> QsResult<bool> {
        self.log("[run] Getting next command".to_string());
        let command = match self.get_next_command().await {
            Ok(c) => c,
            Err(e) => {
                let is_transient = matches!(&e, QsError::MysqlAsyncError(_));
                if is_transient {
                    return Err(e);
                }
                // Permanent: batch was stopped, or no batch_id set
                if let Some(batch_id) = self.batch_id {
                    let _ = self
                        .config
                        .deactivate_batch_run(batch_id, self.user_id)
                        .await;
                }
                return Ok(false);
            }
        };

        match command {
            Some(mut command) => {
                self.log("[run] Executing command".to_string());
                // Mark the command RUN here: if this write fails, the command stays
                // INIT and would be picked up again immediately, so surface it as a
                // transient error to get the caller's backoff instead of hot-looping.
                self.set_command_status("RUN", None, &mut command).await?;
                match self.execute_command(&mut command).await {
                    Ok(_) => self.consecutive_command_errors = 0,
                    Err(e) => {
                        log::error!(
                            "Batch #{} command #{}: {}",
                            self.batch_id.unwrap_or(0),
                            command.id,
                            e
                        );
                        // The command itself is marked ERROR by execute_command;
                        // the batch carries on with the next one. Long runs of
                        // failures are only logged, so a systemic problem stays
                        // visible without killing the remaining commands.
                        self.consecutive_command_errors += 1;
                        if self
                            .consecutive_command_errors
                            .is_multiple_of(CONSECUTIVE_COMMAND_ERROR_WARN_EVERY)
                        {
                            log::warn!(
                                "Batch #{}: {} consecutive command errors, still running (systemic problem? e.g. revoked OAuth)",
                                self.batch_id.unwrap_or(0),
                                self.consecutive_command_errors
                            );
                        }
                    }
                }
                self.log("[run] Command executed".to_string());
                Ok(true)
            }
            None => {
                self.log("[run] No more commands".to_string());
                if let Some(batch_id) = self.batch_id {
                    let _ = self.config.set_batch_finished(batch_id, self.user_id).await;
                }
                Ok(false)
            }
        }
    }

    async fn get_next_command(&self) -> QsResult<Option<QuickStatementsCommand>> {
        match self.batch_id {
            Some(batch_id) => {
                self.config.check_batch_not_stopped(batch_id).await?;
                self.config.get_next_command(batch_id).await
            }
            None => Err(QsError::NoBatchId),
        }
    }

    /// Returns the parent lexeme ID for a form (`L123-F4`) or sense
    /// (`L123-S4`) ID, or `None` for any other entity ID.
    fn lexeme_parent_id(entity_id: &str) -> Option<&str> {
        static RE_SUB_ENTITY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(L\d+)-[SF]\d+$")
                .expect("QuickStatementsBot::lexeme_parent_id:RE_SUB_ENTITY does not compile")
        });
        RE_SUB_ENTITY
            .captures(entity_id)
            .map(|c| c.get(1).expect("capture group 1").as_str())
    }

    /// Returns `parent` as an entity that stands in for one of its forms or
    /// senses, carrying that sub-entity's ID and claims.
    ///
    /// The wikibase crate cannot deserialize forms/senses (they have
    /// `representations`/`glosses` instead of `lemmas`), but commands on them
    /// need the sub-entity's ID and claims for duplicate detection.
    fn lexeme_sub_entity(parent: &wikibase::Entity, entity_id: &str) -> Option<wikibase::Entity> {
        let wikibase::Entity::Lexeme(lexeme) = parent else {
            return None;
        };
        let claims = lexeme
            .forms()
            .iter()
            .find(|form| form.id() == entity_id)
            .map(|form| form.claims())
            .or_else(|| {
                lexeme
                    .senses()
                    .iter()
                    .find(|sense| sense.id() == entity_id)
                    .map(|sense| sense.claims())
            })?;
        Some(wikibase::Entity::new_lexeme(
            entity_id.to_string(),
            vec![],
            claims.clone(),
            String::new(),
            None,
            vec![],
            vec![],
            false,
        ))
    }

    /// Cache key for an entity. Forms and senses are cached through their
    /// parent lexeme, which carries their claims.
    fn cache_key(entity_id: &str) -> &str {
        Self::lexeme_parent_id(entity_id).unwrap_or(entity_id)
    }

    /// Loads the entity a command acts on. Forms and senses are loaded via
    /// their parent lexeme, which is cached and carries their claims.
    async fn load_command_entity(&mut self, entity_id: &str) -> QsResult<wikibase::Entity> {
        let Some(parent_id) = Self::lexeme_parent_id(entity_id) else {
            return self.load_entity(entity_id.to_string()).await;
        };
        let parent = self.load_entity(parent_id.to_string()).await?;
        Self::lexeme_sub_entity(&parent, entity_id)
            .ok_or_else(|| QsError::EntityNotFound(entity_id.to_string()))
    }

    /// Returns true if this command type operates on lexeme sub-entities
    /// and does not require loading the main entity from the API.
    fn is_lexeme_subentity_command(command: &QuickStatementsCommand) -> bool {
        matches!(
            command.json["what"].as_str(),
            Some("lemma")
                | Some("lexical_category")
                | Some("language")
                | Some("representation")
                | Some("grammatical_feature")
                | Some("gloss")
        )
    }

    /// Resolve LAST / LAST_FORM / LAST_SENSE in current_entity_id using last_state.
    fn resolve_current_entity_id(&mut self) {
        if let Some(ref id) = self.current_entity_id {
            let upper = id.to_uppercase();
            if let Some(resolved) = self.last_state.resolve(&upper) {
                self.current_entity_id = Some(resolved.clone());
            }
        }
    }

    async fn prepare_to_execute(
        &mut self,
        command: &QuickStatementsCommand,
    ) -> QsResult<Option<wikibase::Entity>> {
        let command_action = command.get_action().map_err(QsError::InvalidCommand)?;
        self.log(format!("[prepare_to_execute] Action '{}'", command_action));
        // Form/sense creation: resolve LAST but don't load entity
        if command_action == "create" {
            if let Some(entity_type) = command.json["type"].as_str() {
                if entity_type == "form" || entity_type == "sense" {
                    self.current_entity_id = command.get_entity_id_option(&command.json["item"]);
                    self.resolve_current_entity_id();
                    return Ok(None);
                }
            }
        }

        // Add/remove require the main item to be loaded
        if command_action == "add" || command_action == "remove" {
            // Reset
            self.current_property_id = command.get_entity_id_option(&command.json["property"]);
            self.current_entity_id = command.get_entity_id_option(&command.json["item"]);

            // Lexeme sub-entity commands don't need to load the entity
            if Self::is_lexeme_subentity_command(command) {
                self.resolve_current_entity_id();
                return Ok(None);
            }

            // Special case
            if let Some(what) = command.json["what"].as_str() {
                if what == "statement"
                    && command.json["item"].as_str().is_none()
                    && command.json["id"].as_str().is_some()
                {
                    if let Some(q) = command.json["id"].as_str() {
                        let q = QuickStatementsCommand::fix_entity_id(q.to_string());
                        self.current_entity_id = Some(q.clone());
                    }
                }
            }

            self.resolve_current_entity_id();
            let q = match &self.current_entity_id {
                Some(q) => q.to_string(),
                None => return Err(QsError::NoItemAvailable),
            };

            let item = self.load_command_entity(&q).await?;
            Ok(Some(item))
        } else {
            Ok(None)
        }
    }

    async fn load_entity(&mut self, entity_id: String) -> QsResult<wikibase::Entity> {
        let mw_api = self.mw_api.to_owned().ok_or(QsError::NoMwApi)?;

        let revision = self
            .entity_revision
            .iter()
            .filter(|er| er.0 == entity_id)
            .map(|er| er.1)
            .next();

        match self
            .entities
            .load_entity_revision(&mw_api, entity_id.to_string(), revision)
            .await
        {
            Ok(item) => Ok(item.to_owned()),
            Err(e) => self.try_create_fake_entity(entity_id, revision, e),
        }
    }

    /// Commons MediaInfo entities have a designated ID but might not exists, yet are still good to edit.
    /// This function will try to detect this case, and temporarily create a fake entity, or return the original error
    fn try_create_fake_entity(
        &mut self,
        entity_id: String,
        revision: Option<usize>,
        original_error: wikibase::WikibaseError,
    ) -> QsResult<wikibase::Entity> {
        static RE_MEDIA_INFO: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"^M\d+$"#)
                .expect("QuickStatementsBot::try_create_fake_entity:RE_MEDIA_INFO does not compile")
        });

        let mw_api = self.mw_api.to_owned().ok_or(QsError::NoMwApi)?;

        let entity_load_error = |entity_id: String| QsError::EntityLoadError {
            entity_id,
            revision,
            source: original_error,
        };

        if revision.is_some()
            || mw_api.api_url() != COMMONS_API
            || !RE_MEDIA_INFO.is_match(&entity_id)
        {
            return Err(entity_load_error(entity_id));
        }

        let fake_entity =
            wikibase::Entity::new_mediainfo(entity_id.to_owned(), vec![], vec![], vec![], false);
        let fake_entity_json = json!(fake_entity);
        self.entities.set_entity_from_json(&fake_entity_json)?;
        self.entities
            .get_entity(entity_id.clone())
            .ok_or_else(|| entity_load_error(entity_id))
    }

    async fn check_if_user_is_blocked(
        &self,
        command: &mut QuickStatementsCommand,
    ) -> QsResult<bool> {
        // Only check randomly every 20 commands to keep API load down
        if command.id % 20 != 0 {
            return Ok(false);
        }

        let user_name = self
            .config
            .get_user_name(self.user_id)
            .await
            .ok_or(QsError::UserNotFound(self.user_id))?;

        // Reuse the bot's configured API (already has auth, maxlag, retry settings)
        let mut mw_api = self.mw_api.clone().ok_or(QsError::NoMwApi)?;

        QuickStatements::is_user_blocked(&mut mw_api, &user_name).await
    }

    pub async fn execute_command(&mut self, command: &mut QuickStatementsCommand) -> QsResult<()> {
        if matches!(self.check_if_user_is_blocked(command).await, Ok(true)) {
            let _ = self.set_command_status("BLOCKED", None, command).await;
            let _ = self
                .config
                .set_batch_status("BLOCKED", "", self.batch_id.unwrap_or(0), self.user_id)
                .await;
            return Err(QsError::UserBlocked);
        }
        self.log("[execute_command] Init".to_string());
        self.current_property_id = None;
        self.current_entity_id = None;

        self.log("[execute_command] Prep".to_string());
        // Preparation failures (unresolvable LAST, entity fails to load, ...) must
        // mark the command ERROR too, or it stays RUN in the DB forever.
        if let Err(e) = command.insert_last_item_into_sources_and_qualifiers(&self.last_state) {
            self.set_command_status("ERROR", Some(&e), command).await?;
            return Err(QsError::InvalidCommand(e));
        }
        let main_item = match self.prepare_to_execute(command).await {
            Ok(main_item) => main_item,
            Err(e) => {
                let message = e.to_string();
                self.set_command_status("ERROR", Some(&message), command)
                    .await?;
                return Err(e);
            }
        };
        let action = command
            .action_to_execute(&main_item)
            .map_err(QsError::InvalidCommand);

        self.log("[execute_command] Go".to_string());
        match action {
            Ok(action) => match self.run_action(action, command).await {
                Ok(_) => self.set_command_status("DONE", None, command).await,
                Err(e) => {
                    let message = e.to_string();
                    self.set_command_status("ERROR", Some(&message), command)
                        .await?;
                    Err(e)
                }
            },
            Err(e) => {
                let message = e.to_string();
                self.set_command_status("ERROR", Some(&message), command)
                    .await?;
                Err(e)
            }
        }
    }

    fn reset_entities(&mut self, res: &Value, command: &QuickStatementsCommand) {
        self.log("[reset_entities] Init".to_string());

        // Extract the command type to determine LAST_FORM / LAST_SENSE tracking
        let command_type = command.json["type"].as_str().unwrap_or("");
        let command_action = command.json["action"].as_str().unwrap_or("");

        // For ADD_FORM: extract new form ID from the API response
        if command_type == "form" && command_action == "create" {
            if let Some(q) = command.json["item"].as_str() {
                // Like PHP: keep LAST pointing at the parent lexeme
                self.last_state.last = Some(q.to_string());
            }
            if let Some(form_id) = res["form"]["id"].as_str() {
                self.last_state.last_form = Some(form_id.to_string());
                self.log(format!("[reset_entities] LAST_FORM = {}", form_id));
            }
        }

        // For ADD_SENSE: extract new sense ID from the API response
        if command_type == "sense" && command_action == "create" {
            if let Some(q) = command.json["item"].as_str() {
                self.last_state.last = Some(q.to_string());
            }
            if let Some(sense_id) = res["sense"]["id"].as_str() {
                self.last_state.last_sense = Some(sense_id.to_string());
                self.log(format!("[reset_entities] LAST_SENSE = {}", sense_id));
            }
        }

        // Commands on a concrete entity invalidate its cache and pin the
        // revision the edit produced. Only CREATE changes LAST: an add/remove
        // on an existing item (e.g. "Q1 P1 LAST" with sources) must leave LAST
        // pointing at the item that was created earlier in the batch.
        if let Some(q) = command.json["item"].as_str() {
            let upper = q.to_uppercase();
            if !matches!(upper.as_str(), "LAST" | "LAST_FORM" | "LAST_SENSE") {
                self.log("[reset_entities] Start".to_string());
                let cache_key = Self::cache_key(q);
                self.entities.remove_entity(cache_key);
                if let Some(revision_id) = res["pageinfo"]["lastrevid"].as_u64() {
                    self.entity_revision.retain(|er| er.0 != cache_key);
                    self.entity_revision
                        .push_front((cache_key.to_string(), revision_id as usize));
                    self.entity_revision.truncate(5); // Keep only the last 5 around to save RAM
                }
                self.log("[reset_entities] End".to_string());
            }
        }

        // Cache the full entity from the API response (e.g. wbeditentity).
        // The entity in a CREATE response is the new item, which becomes LAST.
        match &res["entity"] {
            serde_json::Value::Null => {}
            entity_json => {
                if let Some(q) = wikibase::entity_diff::EntityDiff::get_entity_id(entity_json) {
                    if command_action == "create" && !matches!(command_type, "form" | "sense") {
                        // CREATE / CREATE_LEXEME / CREATE_PROPERTY: LAST is the new entity
                        self.last_state.last = Some(q.to_owned());
                        self.last_state.last_form = None;
                        self.last_state.last_sense = None;
                    }
                    let cache_key = Self::cache_key(&q);
                    if Self::lexeme_parent_id(&q).is_some() {
                        // The wikibase crate cannot deserialize forms/senses; drop the
                        // parent lexeme so its now-stale claims are reloaded next time.
                        self.entities.remove_entity(cache_key);
                    } else if let Err(e) = self.entities.set_entity_from_json(entity_json) {
                        log::error!("Failed to set entity from JSON for {}: {}", q, e);
                    }
                    // The full entity is now cached; drop any revision pin so the next
                    // load uses the cache instead of an anonymous fetch from a possibly
                    // lagging replica (which may not even know a new entity yet).
                    self.entity_revision.retain(|er| er.0 != cache_key);
                }
            }
        }
    }

    fn add_summary(
        &self,
        params: &mut HashMap<String, String>,
        command: &mut QuickStatementsCommand,
    ) {
        let summary: String = match self.batch_id {
            Some(_) => format!(
                "[[:toollabs:quickstatements/#/batch/{}|batch #{}]]",
                command.batch_id, command.batch_id
            ),
            // Run from the browser: the frontend sets the summary, with the
            // temporary batch ID for EditGroups
            None => match command.json["summary"].as_str() {
                Some(summary) => summary.to_string(),
                None => return,
            },
        };
        let new_summary = match &params.get("summary") {
            Some(s) => s.to_string() + "; " + &summary,
            None => summary,
        };
        params.insert("summary".to_string(), new_summary);
    }

    /// The CSRF token to send with edits, fetched once per batch: MediaWiki
    /// ties it to the session, not to a single edit. Fetching one for every
    /// command (and every retry) would add a third again to the requests each
    /// edit costs, which matter under Wikimedia's API rate limits.
    async fn edit_token(&mut self, mw_api: &mut wikimisc::mediawiki::api::Api) -> QsResult<String> {
        if let Some(token) = &self.edit_token {
            return Ok(token.clone());
        }
        let token = mw_api.get_edit_token().await?;
        self.edit_token = Some(token.clone());
        Ok(token)
    }

    async fn run_action(&mut self, j: Value, command: &mut QuickStatementsCommand) -> QsResult<()> {
        if !j["already_done"].is_null() {
            return Ok(());
        }

        self.log("[run_action] Init".to_string());

        let mut params: HashMap<String, String> = HashMap::new();
        let action = j
            .as_object()
            .ok_or_else(|| QsError::InvalidCommand("Action is not a JSON object".into()))?;
        for (k, v) in action {
            let value = v.as_str().ok_or_else(|| QsError::InvalidApiParam {
                name: k.clone(),
                value: v.to_string(),
            })?;
            params.insert(k.clone(), value.to_string());
        }
        self.add_summary(&mut params, command);
        // Bots pass bot=1 so their edits do not flood watchlists. For users
        // without the bot flag MediaWiki ignores it, so this is safe to send
        // unconditionally.
        params.insert("bot".to_string(), "1".to_string());
        self.log("[run_action] Summary added".to_string());

        let mut mw_api = self.mw_api.to_owned().ok_or(QsError::NoMwApi)?;

        const MAX_JSON_RETRIES: usize = 3;
        const MAX_THROTTLE_RETRIES: usize = 10;
        let mut json_retries = 0usize;
        let mut throttle_retries = 0usize;
        loop {
            let token = self.edit_token(&mut mw_api).await?;
            params.insert("token".to_string(), token);

            self.log("[run_action] Pre  post_query_api_json_mut".to_string());
            let res = match mw_api.post_query_api_json_mut(&params).await {
                Ok(x) => x,
                // Usually an HTML rate-limit page, i.e. the edit was rejected. If the
                // edit was applied and only the response was lost, this retry may
                // duplicate it; MediaWiki offers no idempotency token to prevent that.
                Err(wikimisc::mediawiki::MediaWikiError::Serde(_))
                    if json_retries < MAX_JSON_RETRIES =>
                {
                    json_retries += 1;
                    self.log(format!(
                        "[run_action] Non-JSON API response, retrying ({}/{})",
                        json_retries, MAX_JSON_RETRIES
                    ));
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            self.log("[run_action] Post post_query_api_json_mut".to_string());

            let retry_after = self.check_run_action_result(res, &params, command)?;
            match retry_after {
                None => {
                    // Pace edits with the current adaptive delay, then relax it
                    if self.adaptive_delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(self.adaptive_delay_ms)).await;
                    }
                    self.decay_delay();
                    return Ok(());
                }
                Some(d) => {
                    throttle_retries += 1;
                    if throttle_retries > MAX_THROTTLE_RETRIES {
                        return Err(QsError::TooManyThrottleRetries {
                            retries: throttle_retries,
                            command_id: command.id,
                        });
                    }
                    tokio::time::sleep(d).await;
                }
            }
        }
    }

    /// Checks the command result.
    /// Returns Ok(None) when done, Ok(Some(duration)) to retry after sleeping, Err on fatal error.
    fn check_run_action_result(
        &mut self,
        res: Value,
        params: &HashMap<String, String>,
        command: &mut QuickStatementsCommand,
    ) -> QsResult<Option<Duration>> {
        static RE_QUAL_OK: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("^The statement has already a qualifier with hash")
                .expect("QuickStatementsBot::run_action:RE_QUAL_OK does not compile")
        });
        static RE_REF_OK: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("^The statement has already a reference with hash")
                .expect("QuickStatementsBot::run_action:RE_REF_OK does not compile")
        });

        match res["success"].as_i64() {
            Some(num) => {
                if num == 1 {
                    self.reset_entities(&res, command);
                    Ok(None)
                } else {
                    Err(QsError::ApiResultError(format!(
                        "Success flag is '{num}' in API result"
                    )))
                }
            }
            None => {
                // Check for rate limiting / throttle — handle both old and new Wikimedia error formats
                let error_code = res["error"]["code"].as_str().unwrap_or("");
                if error_code == "maxlag" {
                    let lag = res["error"]["lag"].as_f64().unwrap_or(5.0);
                    let lag_ms = (lag.ceil() as u64 + 1) * 1000;
                    let sleep_ms = self.bump_backoff("maxlag").max(lag_ms);
                    log::warn!(
                        "Batch #{}: Maxlag exceeded (lag: {}s), sleeping {}ms",
                        self.batch_id.unwrap_or(0),
                        lag,
                        sleep_ms
                    );
                    return Ok(Some(Duration::from_millis(sleep_ms)));
                }
                if matches!(error_code, "ratelimited" | "actionthrottled") {
                    let sleep_ms = self.bump_backoff("throttle");
                    log::warn!(
                        "Batch #{}: Rate limited by API (code: {}), sleeping {}ms",
                        self.batch_id.unwrap_or(0),
                        error_code,
                        sleep_ms
                    );
                    return Ok(Some(Duration::from_millis(sleep_ms)));
                }
                // The session (and with it the cached CSRF token) is gone:
                // fetch a new token and retry the edit.
                if matches!(error_code, "badtoken" | "notoken") {
                    self.edit_token = None;
                    return Ok(Some(Duration::ZERO));
                }
                if let Some(arr) = res["error"]["messages"].as_array() {
                    let throttled = arr.iter().any(|a| {
                        matches!(
                            a["name"].as_str(),
                            Some("actionthrottledtext" | "ratelimited")
                        )
                    });
                    if throttled {
                        let sleep_ms = self.bump_backoff("throttle");
                        log::warn!(
                            "Batch #{}: Throttled by API, sleeping {}ms",
                            self.batch_id.unwrap_or(0),
                            sleep_ms
                        );
                        return Ok(Some(Duration::from_millis(sleep_ms)));
                    }
                }
                if let Some(s) = res["error"]["info"].as_str() {
                    command.json["meta"]["message"] = json!(s);
                    // That qualifier/reference already exists: logically a success,
                    // so keep LAST and the entity cache in sync like a normal success
                    if RE_QUAL_OK.is_match(s) || RE_REF_OK.is_match(s) {
                        self.reset_entities(&res, command);
                        return Ok(None);
                    }
                }
                log::error!("COMMAND ERROR #{}:\n{:?}\n{}", command.id, params, res);
                Err(QsError::ApiResultError(
                    "No success flag set in API result".to_string(),
                ))
            }
        }
    }

    // LAST / LAST_FORM / LAST_SENSE are maintained by reset_entities() from the
    // API response; setting them here as well would overwrite e.g. a freshly
    // created entity ID with None.
    async fn set_command_status(
        &self,
        status: &str,
        message: Option<&str>,
        command: &mut QuickStatementsCommand,
    ) -> QsResult<()> {
        let Some(batch_id) = self.batch_id else {
            return Ok(());
        };

        // Write LAST state first: if this DB write fails we bail out before
        // updating the command status, keeping the two in sync. In the worst
        // case the LAST state is stale but the command is still RUN/INIT and
        // will be retried.
        self.config
            .set_last_state_for_batch(batch_id, &self.last_state)
            .await
            .ok_or(QsError::LastStateUpdateFailed(batch_id))?;
        self.config
            .set_command_status(command, status, message.map(|s| s.to_string()))
            .await
            .ok_or(QsError::CommandStatusUpdateFailed {
                batch_id,
                command_id: command.id,
            })?;

        let result = match status {
            "DONE" => "done",
            "ERROR" => "error",
            _ => return Ok(()),
        };
        wikimisc::metrics::counter!("qs_commands_total", "result" => result).increment(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wikimisc::wikibase::EntityTrait;

    fn test_bot() -> QuickStatementsBot {
        let config = Arc::new(QuickStatements::new_for_tests());
        QuickStatementsBot::new(config, Some(1), 0)
    }

    fn test_lexeme_json() -> Value {
        json!({
            "type": "lexeme",
            "id": "L1",
            "lemmas": {},
            "language": "Q1860",
            "lexicalCategory": "Q1084",
            "claims": {},
            "forms": [],
            "senses": [{
                "id": "L1-S1",
                "glosses": {},
                "claims": {
                    "P31": [{
                        "mainsnak": {"snaktype": "novalue", "property": "P31"},
                        "type": "statement",
                        "id": "L1-S1$abc",
                        "rank": "normal"
                    }]
                }
            }]
        })
    }

    #[test]
    fn lexeme_parent_id_detects_forms_and_senses() {
        assert_eq!(
            QuickStatementsBot::lexeme_parent_id("L123-S4"),
            Some("L123")
        );
        assert_eq!(
            QuickStatementsBot::lexeme_parent_id("L123-F4"),
            Some("L123")
        );
        assert_eq!(QuickStatementsBot::lexeme_parent_id("L123"), None);
        assert_eq!(QuickStatementsBot::lexeme_parent_id("Q123"), None);
        assert_eq!(QuickStatementsBot::lexeme_parent_id("L123-S"), None);
    }

    #[test]
    fn lexeme_sub_entity_uses_sub_entity_claims() {
        let parent = wikibase::Entity::new_from_json(&test_lexeme_json()).unwrap();
        let sense = QuickStatementsBot::lexeme_sub_entity(&parent, "L1-S1").unwrap();
        assert_eq!(sense.id(), "L1-S1");
        assert_eq!(sense.claims().len(), 1);
        assert!(QuickStatementsBot::lexeme_sub_entity(&parent, "L1-S2").is_none());
    }

    // Editing a form/sense makes the cached parent lexeme's claims stale, so it
    // must be dropped; forms/senses themselves cannot be cached. LAST must not
    // move to the edited sub-entity.
    #[test]
    fn reset_entities_invalidates_parent_lexeme_for_sub_entity() {
        let mut bot = test_bot();
        bot.last_state.last = Some("L99".to_string());
        bot.entities
            .set_entity_from_json(&test_lexeme_json())
            .unwrap();
        assert!(bot.entities.has_entity("L1"));

        let command = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"statement","item":"L1-S1"}),
        );
        bot.reset_entities(&json!({"success":1,"pageinfo":{"lastrevid":42}}), &command);

        assert_eq!(bot.last_state.last, Some("L99".to_string()));
        assert!(!bot.entities.has_entity("L1"));
        assert_eq!(bot.entity_revision.front(), Some(&("L1".to_string(), 42)));
    }

    #[test]
    fn reset_entities_add_form_keeps_last_on_lexeme() {
        let mut bot = test_bot();
        let command = QuickStatementsCommand::new_from_json(&json!({
            "action":"create","type":"form","item":"L1"
        }));
        let res = json!({"success":1,"form":{"id":"L1-F2"}});

        bot.reset_entities(&res, &command);

        assert_eq!(bot.last_state.last, Some("L1".to_string()));
        assert_eq!(bot.last_state.last_form, Some("L1-F2".to_string()));
    }

    // A statement on an existing item that uses LAST as its value, plus a
    // sources sub-command, must resolve LAST to the created item in both
    // steps (issue #4).
    #[test]
    fn add_statement_with_sources_keeps_last_for_subcommands() {
        let mut bot = test_bot();
        bot.last_state.last = Some("Q142312910".to_string());

        let mut statement = QuickStatementsCommand::new_from_json(&json!({
            "action":"add","what":"statement","item":"Q1339","property":"P3373",
            "datavalue":{"type":"wikibase-entityid","value":{"id":"LAST"}}
        }));
        statement
            .insert_last_item_into_sources_and_qualifiers(&bot.last_state)
            .unwrap();
        assert_eq!(statement.json["datavalue"]["value"]["id"], "Q142312910");

        bot.reset_entities(&json!({"success":1,"pageinfo":{"lastrevid":1}}), &statement);
        assert_eq!(bot.last_state.last.as_deref(), Some("Q142312910"));

        let mut sources = QuickStatementsCommand::new_from_json(&json!({
            "action":"add","what":"sources","item":"Q1339","property":"P3373",
            "datavalue":{"type":"wikibase-entityid","value":{"id":"LAST"}},
            "sources":[{"prop":"P248","value":{"type":"wikibase-entityid","value":{"id":"Q36578"}}}]
        }));
        sources
            .insert_last_item_into_sources_and_qualifiers(&bot.last_state)
            .unwrap();
        assert_eq!(sources.json["datavalue"]["value"]["id"], "Q142312910");
    }

    #[test]
    fn add_summary_links_batch_or_uses_command_summary() {
        let mut command =
            QuickStatementsCommand::new_from_json(&json!({"summary":"#temporary_batch_1"}));
        command.batch_id = 7;
        let mut params = HashMap::new();
        test_bot().add_summary(&mut params, &mut command);
        assert_eq!(
            params["summary"],
            "[[:toollabs:quickstatements/#/batch/7|batch #7]]"
        );

        let config = Arc::new(QuickStatements::new_for_tests());
        let browser_bot = QuickStatementsBot::new(config, None, 0);
        let mut params = HashMap::new();
        browser_bot.add_summary(&mut params, &mut command);
        assert_eq!(params["summary"], "#temporary_batch_1");
    }

    #[test]
    fn check_run_action_result_create_updates_last_state() {
        let mut bot = test_bot();
        let mut command =
            QuickStatementsCommand::new_from_json(&json!({"action":"create","type":"item"}));
        let res = json!({
            "success":1,
            "entity":{"type":"item","id":"Q5","labels":{},"descriptions":{},"aliases":{},"claims":{}},
            "pageinfo":{"lastrevid":123}
        });

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(result.unwrap(), None);
        assert_eq!(bot.last_state.last, Some("Q5".to_string()));
    }

    // Adding a statement to an existing item must not move LAST. Otherwise a
    // following sources command resolves its "LAST" datavalue to the subject
    // item instead of the item created earlier in the batch.
    #[test]
    fn check_run_action_result_add_does_not_change_last() {
        let mut bot = test_bot();
        bot.last_state.last = Some("Q999".to_string());
        let mut command = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"statement","item":"Q5"}),
        );
        let res = json!({"success":1,"pageinfo":{"lastrevid":123}});

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(result.unwrap(), None);
        assert_eq!(bot.last_state.last, Some("Q999".to_string()));
    }

    // "Already exists" API errors are logically a success, but must not move
    // LAST either.
    #[test]
    fn check_run_action_result_existing_qualifier_updates_last_state() {
        let mut bot = test_bot();
        bot.last_state.last = Some("Q999".to_string());
        let mut command = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"qualifier","item":"Q123"}),
        );
        let res = json!({"error":
            {"info":"The statement has already a qualifier with hash deadbeef"}});

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(result.unwrap(), None);
        assert_eq!(bot.last_state.last, Some("Q999".to_string()));
    }

    #[test]
    fn check_run_action_result_existing_reference_updates_last_state() {
        let mut bot = test_bot();
        bot.last_state.last = Some("Q999".to_string());
        let mut command = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"sources","item":"Q123"}),
        );
        let res = json!({"error":
            {"info":"The statement has already a reference with hash deadbeef"}});

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(result.unwrap(), None);
        assert_eq!(bot.last_state.last, Some("Q999".to_string()));
    }

    #[test]
    fn check_run_action_result_other_error_is_fatal() {
        let mut bot = test_bot();
        let mut command = QuickStatementsCommand::new_from_json(&json!({"item":"Q123"}));
        let res = json!({"error":{"code":"failed-save","info":"Some other error"}});

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert!(matches!(result, Err(QsError::ApiResultError(_))));
        assert_eq!(bot.last_state.last, None);
    }

    #[test]
    fn check_run_action_result_maxlag_is_retried() {
        let mut bot = test_bot();
        let mut command = QuickStatementsCommand::new_from_json(&json!({"item":"Q123"}));
        let res = json!({"error":{"code":"maxlag","lag":3.2}});

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(result.unwrap(), Some(Duration::from_millis(5000)));
    }

    // Repeated pushback must double the backoff (capped), and successful edits
    // must decay it back to the configured floor
    #[test]
    fn adaptive_delay_backoff_doubles_and_decays() {
        let mut bot = test_bot();
        bot.min_delay_ms = 0;
        bot.adaptive_delay_ms = 0;

        assert_eq!(bot.bump_backoff("throttle"), THROTTLE_BACKOFF_MIN_MS);
        assert_eq!(bot.bump_backoff("throttle"), 2 * THROTTLE_BACKOFF_MIN_MS);
        for _ in 0..10 {
            bot.bump_backoff("throttle");
        }
        assert_eq!(bot.adaptive_delay_ms, THROTTLE_BACKOFF_MAX_MS);

        for _ in 0..20 {
            bot.decay_delay();
        }
        assert_eq!(bot.adaptive_delay_ms, 0);
    }

    #[test]
    fn adaptive_delay_respects_configured_floor() {
        let mut bot = test_bot();
        bot.min_delay_ms = 250;
        bot.adaptive_delay_ms = THROTTLE_BACKOFF_MIN_MS;

        for _ in 0..20 {
            bot.decay_delay();
        }
        assert_eq!(bot.adaptive_delay_ms, 250);
    }

    #[test]
    fn check_run_action_result_ratelimited_backs_off_exponentially() {
        let mut bot = test_bot();
        bot.min_delay_ms = 0;
        bot.adaptive_delay_ms = 0;
        let mut command = QuickStatementsCommand::new_from_json(&json!({"item":"Q123"}));
        let res = json!({"error":{"code":"ratelimited"}});

        let first = bot.check_run_action_result(res.clone(), &HashMap::new(), &mut command);
        let second = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(
            first.unwrap(),
            Some(Duration::from_millis(THROTTLE_BACKOFF_MIN_MS))
        );
        assert_eq!(
            second.unwrap(),
            Some(Duration::from_millis(2 * THROTTLE_BACKOFF_MIN_MS))
        );
    }

    #[test]
    fn check_run_action_result_throttled_message_backs_off() {
        let mut bot = test_bot();
        bot.min_delay_ms = 0;
        bot.adaptive_delay_ms = 0;
        let mut command = QuickStatementsCommand::new_from_json(&json!({"item":"Q123"}));
        let res = json!({"error":{"messages":[{"name":"actionthrottledtext"}]}});

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(
            result.unwrap(),
            Some(Duration::from_millis(THROTTLE_BACKOFF_MIN_MS))
        );
    }

    // A rejected CSRF token must be fetched again, not retried as is
    #[test]
    fn check_run_action_result_badtoken_drops_the_cached_token() {
        let mut bot = test_bot();
        bot.edit_token = Some("stale".to_string());
        let mut command = QuickStatementsCommand::new_from_json(&json!({"item":"Q123"}));
        let res = json!({"error":{"code":"badtoken","info":"Invalid CSRF token."}});

        let result = bot.check_run_action_result(res, &HashMap::new(), &mut command);

        assert_eq!(result.unwrap(), Some(Duration::ZERO));
        assert_eq!(bot.edit_token, None);
    }

    // Fetching a token per edit would add a request per command to the API
    // load; it is cached for the batch, and only a rejection drops it
    #[tokio::test]
    async fn edit_token_is_fetched_once_per_batch() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let siteinfo: Value =
            serde_json::from_str(include_str!("../test_data/siteinfo_wikidata.json")).unwrap();
        Mock::given(method("GET"))
            .and(query_param("meta", "siteinfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&siteinfo))
            .mount(&server)
            .await;
        Mock::given(query_param("meta", "tokens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "batchcomplete": "",
                "query": {"tokens": {"csrftoken": "+\\"}}
            })))
            .mount(&server)
            .await;
        let mut api = crate::new_api(&format!("{}/w/api.php", server.uri()))
            .await
            .unwrap();
        let mut bot = test_bot();

        assert_eq!(bot.edit_token(&mut api).await.unwrap(), "+\\");
        assert_eq!(bot.edit_token(&mut api).await.unwrap(), "+\\");
        bot.edit_token = None;
        assert_eq!(bot.edit_token(&mut api).await.unwrap(), "+\\");

        let token_requests = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| {
                request
                    .url
                    .query()
                    .is_some_and(|query| query.contains("meta=tokens"))
            })
            .count();
        assert_eq!(token_requests, 2);
    }
}
