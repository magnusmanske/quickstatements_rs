use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;
use wikimisc::wikibase::{self, *};

/// Holds the current LAST / LAST_FORM / LAST_SENSE entity IDs.
/// Mirrors the PHP fields last_item / last_form / last_sense.
#[derive(Debug, Clone, Default)]
pub struct LastEntityState {
    pub last: Option<String>,
    pub last_form: Option<String>,
    pub last_sense: Option<String>,
}

impl LastEntityState {
    /// Encode into a single string for DB storage (pipe-delimited, backward compatible).
    pub fn encode(&self) -> String {
        let last = self.last.as_deref().unwrap_or("");
        let form = self.last_form.as_deref().unwrap_or("");
        let sense = self.last_sense.as_deref().unwrap_or("");
        if form.is_empty() && sense.is_empty() {
            last.to_string()
        } else {
            format!("{}|{}|{}", last, form, sense)
        }
    }

    /// Decode from a DB-stored string (pipe-delimited, backward compatible).
    pub fn decode(stored: &str) -> Self {
        if stored.contains('|') {
            let parts: Vec<&str> = stored.splitn(3, '|').collect();
            Self {
                last: Some(parts[0].to_string()).filter(|s| !s.is_empty()),
                last_form: parts
                    .get(1)
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty()),
                last_sense: parts
                    .get(2)
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty()),
            }
        } else {
            Self {
                last: Some(stored.to_string()).filter(|s| !s.is_empty()),
                last_form: None,
                last_sense: None,
            }
        }
    }

    /// Resolve a keyword (LAST, LAST_FORM, LAST_SENSE) to its current value.
    pub fn resolve(&self, keyword: &str) -> Option<&String> {
        match keyword {
            "LAST" => self.last.as_ref(),
            "LAST_FORM" => self.last_form.as_ref(),
            "LAST_SENSE" => self.last_sense.as_ref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuickStatementsCommand {
    pub id: i64,
    pub batch_id: i64,
    pub num: i64,
    pub json: Value,
    pub status: String,
    pub message: String,
    pub ts_change: String,
}

impl QuickStatementsCommand {
    pub fn from_row(r: &(i64, i64, i64, String, String, String, String)) -> Self {
        Self {
            id: r.0,
            batch_id: r.1,
            num: r.2,
            // Must be a JSON object: `json["meta"]["status"] = ...` panics on
            // arrays/strings/numbers (e.g. "[]" from PHP's json_encode)
            json: serde_json::from_str(&r.3)
                .ok()
                .filter(Value::is_object)
                .unwrap_or(json!({})),
            status: r.4.to_owned(),
            message: r.5.to_owned(),
            ts_change: r.6.to_owned(),
        }
    }

    pub fn new_from_json(json: &Value) -> Self {
        Self {
            id: -1,
            batch_id: -1,
            num: -1,
            json: json.clone(),
            status: String::new(),
            message: String::new(),
            ts_change: String::new(),
        }
    }

    fn is_valid_command(&self) -> Result<(), String> {
        if !self.json.is_object() {
            return Err(format!("Not a valid command: {:?}", self));
        }
        Ok(())
    }

    pub fn action_remove_statement(&self, statement_id: String) -> Result<Value, String> {
        Ok(json!({"action":"wbremoveclaims","claim":statement_id}))
    }

    pub fn action_remove_sitelink(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let site = match self.json["site"].as_str() {
            Some(s) => s,
            None => return Err("site not set".to_string()),
        };
        // Removing a sitelink that isn't there is a no-op, not an API error
        let has_sitelink = item
            .sitelinks()
            .as_ref()
            .map(|sitelinks| sitelinks.iter().any(|sl| sl.site() == site))
            .unwrap_or(false);
        if !has_sitelink {
            return self.already_done();
        }
        // Pass empty title to action_set_sitelink_with_title instead of mutating self.json
        self.action_set_sitelink_with_title(item, site, "")
    }

    pub fn action_set_sitelink(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let site = match &self.json["site"].as_str() {
            Some(s) => s.to_owned(),
            None => return Err("site not set".to_string()),
        };
        let title = match &self.json["value"].as_str() {
            Some(s) => s.to_owned(),
            None => return Err("value (title) not set".to_string()),
        };
        self.action_set_sitelink_with_title(item, site, title)
    }

    fn action_set_sitelink_with_title(
        &self,
        item: &wikibase::Entity,
        site: &str,
        title: &str,
    ) -> Result<Value, String> {
        // Check if this same sitelink is already set
        if let Some(sitelinks) = item.sitelinks() {
            let title_underscores = title.replace(' ', "_");
            for sl in sitelinks {
                if sl.site() == site && sl.title().replace(' ', "_") == title_underscores {
                    return self.already_done();
                }
            }
        }

        Ok(json!({
            "action":"wbsetsitelink",
            "id":self.get_prefixed_id(item.id()),
            "linksite":site,
            "linktitle":title,
        }))
    }

    fn already_done(&self) -> Result<Value, String> {
        Ok(json!({"already_done":1}))
    }

    fn action_add_statement(&self, item: &wikibase::Entity) -> Result<Value, String> {
        // "!P123"-style commands force a new statement even if an identical one exists
        let force_new = self.json["new_statement"].as_i64().unwrap_or(0) != 0
            || self.json["new_statement"].as_bool().unwrap_or(false);
        if !force_new {
            if let Some(_statement_id) = self.get_statement_id(item)? {
                //println!("Such a statement already exists as {}", &statement_id);
                return self.already_done();
            }
        }
        let q = item.id().to_string();
        let property = match self.json["property"].as_str() {
            Some(p) => p.to_owned(),
            None => return Err("Property not found".to_string()),
        };
        let snaktype = self.get_snak_type_for_datavalue(&self.json["datavalue"])?;

        let mut ret = json!({
            "action":"wbcreateclaim",
            "entity":self.get_prefixed_id(&q),
            "snaktype":snaktype,
            "property":property,
        });
        // The API rejects a value parameter unless snaktype is "value"
        if snaktype == "value" {
            ret["value"] = json!(serde_json::to_string(&self.json["datavalue"]["value"])
                .map_err(|e| format!("{:?}", e))?);
        }
        Ok(ret)
    }

    fn action_set_label(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let language = self.json["language"]
            .as_str()
            .ok_or("Can't find language".to_string())?;
        let text = self.json["value"]
            .as_str()
            .ok_or("Can't find text (=value)".to_string())?;
        if let Some(s) = item.label_in_locale(language) {
            if s == text {
                return self.already_done();
            }
        }
        Ok(
            json!({"action":"wbsetlabel","id":self.get_prefixed_id(item.id()),"language":language,"value":text}),
        )
    }

    fn action_set_description(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let language = self.json["language"]
            .as_str()
            .ok_or("Can't find language".to_string())?;
        let text = self.json["value"]
            .as_str()
            .ok_or("Can't find text (=value)".to_string())?;
        if let Some(s) = item.description_in_locale(language) {
            if s == text {
                return self.already_done();
            }
        }
        Ok(
            json!({"action":"wbsetdescription","id":self.get_prefixed_id(item.id()),"language":language,"value":text}),
        )
    }

    fn replace_last_item(&self, v: &mut Value, state: &LastEntityState) -> Result<(), String> {
        if !v.is_object() {
            return Ok(());
        }
        match &v["type"].as_str() {
            Some("wikibase-entityid") => {}
            _ => return Ok(()),
        }
        match &v["value"]["id"].as_str() {
            Some(id) => {
                let fixed = QuickStatementsCommand::fix_entity_id(id.to_string());
                if let Some(resolved) = state.resolve(&fixed) {
                    v["value"]["id"] = json!(resolved);
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Replaces LAST / LAST_FORM / LAST_SENSE in the command with the tracked IDs.
    /// This method is called propagateLastItem in the PHP version.
    pub fn insert_last_item_into_sources_and_qualifiers(
        &mut self,
        state: &LastEntityState,
    ) -> Result<(), String> {
        let mut json = self.json.clone();
        if let Some(item_str) = self.json["item"].as_str() {
            let upper = item_str.trim().to_uppercase();
            if let Some(resolved) = state.resolve(&upper) {
                json["item"] = json!(resolved);
            }
        }
        if json["datavalue"].is_object() {
            self.replace_last_item(&mut json["datavalue"], state)?;
        }
        // Only touch qualifier if it is an object with a non-null "value" object inside
        if json["qualifier"].is_object() && json["qualifier"]["value"].is_object() {
            self.replace_last_item(&mut json["qualifier"]["value"], state)?;
        }
        if json.get("sources").is_some_and(|s| s.is_array()) {
            if let Some(arr) = json["sources"].as_array_mut() {
                // Sources are {"prop":"P123","value":{datavalue}} wrappers; the
                // datavalue to resolve is one level down.
                for source in arr {
                    if let Some(datavalue) = source.get_mut("value") {
                        self.replace_last_item(datavalue, state)?
                    }
                }
            }
        }
        self.json = json;
        Ok(())
    }

    fn action_add_alias(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let language = self.json["language"]
            .as_str()
            .ok_or("Can't find language".to_string())?;
        let text = self.json["value"]
            .as_str()
            .ok_or("Can't find text (=value)".to_string())?;
        Ok(
            json!({"action":"wbsetaliases","id":self.get_prefixed_id(item.id()),"language":language,"add":text}),
        )
    }

    fn action_remove_alias(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let language = self.json["language"]
            .as_str()
            .ok_or("Can't find language".to_string())?;
        let text = self.json["value"]
            .as_str()
            .ok_or("Can't find text (=value)".to_string())?;
        Ok(
            json!({"action":"wbsetaliases","id":self.get_prefixed_id(item.id()),"language":language,"remove":text}),
        )
    }

    fn action_add_qualifier(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let statement_id = match self.get_statement_id(item)? {
            Some(id) => id,
            None => {
                return Err(format!(
                    "add_qualifier: Could not get statement ID for {:?}",
                    self
                ))
            }
        };

        let qual_prop = match self.json["qualifier"]["prop"].as_str() {
            Some(p) => self.check_prop(p)?,
            None => return Err("Incomplete command parameters: prop".to_string()),
        };

        // The datavalue is at qualifier.value, one level below the qualifier itself
        let snaktype = self.get_snak_type_for_datavalue(&self.json["qualifier"]["value"])?;

        let mut ret = json!({
            "action":"wbsetqualifier",
            "claim":statement_id,
            "property":qual_prop,
            "snaktype":snaktype,
        });
        // The API rejects a value parameter unless snaktype is "value"
        if snaktype == "value" {
            let qual_value = &self.json["qualifier"]["value"]["value"];
            if !qual_value.is_string() && !qual_value.is_object() {
                return Err("Incomplete command parameters: value.value".to_string());
            }
            ret["value"] =
                json!(serde_json::to_string(&qual_value).map_err(|e| format!("{:?}", e))?);
        }
        Ok(ret)
    }

    fn action_add_sources(&self, item: &wikibase::Entity) -> Result<Value, String> {
        let statement_id = match self.get_statement_id(item)? {
            Some(id) => id,
            None => {
                return Err(format!(
                    "add_sources: Could not get statement ID for {:?}",
                    self
                ))
            }
        };

        let snaks = match &self.json["sources"].as_array() {
            Some(sources) => {
                let mut snaks = json!({});
                for source in sources.iter() {
                    //println!("SOURCE: {}", &source);
                    let prop = match source["prop"].as_str() {
                        Some(prop) => prop,
                        None => return Err("No prop value in source".to_string()),
                    };
                    let prop = self.check_prop(prop)?;
                    // The datavalue is at source.value, one level below the source itself
                    let snaktype = self.get_snak_type_for_datavalue(&source["value"])?;
                    let snak = match snaktype.as_str() {
                        "value" => json!({
                            "property":&prop,
                            "snaktype":"value",
                            "datavalue":source["value"],
                        }),
                        other => json!({
                            "property":&prop,
                            "snaktype":other,
                        }),
                    };
                    if snaks[&prop].as_array().is_none() {
                        snaks[&prop] = json!([]);
                    }
                    snaks[prop]
                        .as_array_mut()
                        .ok_or(
                            "QuickStatementsBot::add_sources snaks[prop] does not as_array_mut()"
                                .to_string(),
                        )?
                        .push(snak);
                }
                snaks
            }
            None => return Err("Incomplete command parameters: sources".to_string()),
        };

        Ok(json!({
            "action":"wbsetreference",
            "statement":statement_id,
            "snaks":serde_json::to_string(&snaks).map_err(|e|format!("{:?}",e))?,
        }))
    }

    fn action_set_lemma(&self) -> Result<Value, String> {
        let item = self.json["item"].as_str().ok_or("SetLemma: item not set")?;
        let language = self.json["language"]
            .as_str()
            .ok_or("SetLemma: language not set")?;
        let value = self.json["value"]
            .as_str()
            .ok_or("SetLemma: value not set")?;
        let data = serde_json::to_string(&json!({
            "lemmas": {
                language: {"language": language, "value": value}
            }
        }))
        .map_err(|e| format!("SetLemma: {:?}", e))?;
        Ok(json!({
            "action": "wbeditentity",
            "id": item,
            "data": data,
        }))
    }

    fn action_set_lexical_category(&self) -> Result<Value, String> {
        let item = self.json["item"]
            .as_str()
            .ok_or("SetLexicalCategory: item not set")?;
        let value = self.json["value"]
            .as_str()
            .ok_or("SetLexicalCategory: value not set")?;
        let data = serde_json::to_string(&json!({
            "lexicalCategory": value
        }))
        .map_err(|e| format!("SetLexicalCategory: {:?}", e))?;
        Ok(json!({
            "action": "wbeditentity",
            "id": item,
            "data": data,
        }))
    }

    fn action_set_language(&self) -> Result<Value, String> {
        let item = self.json["item"]
            .as_str()
            .ok_or("SetLanguage: item not set")?;
        let value = self.json["value"]
            .as_str()
            .ok_or("SetLanguage: value not set")?;
        let data = serde_json::to_string(&json!({
            "language": value
        }))
        .map_err(|e| format!("SetLanguage: {:?}", e))?;
        Ok(json!({
            "action": "wbeditentity",
            "id": item,
            "data": data,
        }))
    }

    fn action_set_form_representation(&self) -> Result<Value, String> {
        let item = self.json["item"]
            .as_str()
            .ok_or("SetFormRepresentation: item not set")?;
        let language = self.json["language"]
            .as_str()
            .ok_or("SetFormRepresentation: language not set")?;
        let value = self.json["value"]
            .as_str()
            .ok_or("SetFormRepresentation: value not set")?;
        let data = serde_json::to_string(&json!({
            "representations": {
                language: {"language": language, "value": value}
            }
        }))
        .map_err(|e| format!("SetFormRepresentation: {:?}", e))?;
        Ok(json!({
            "action": "wbleditformelements",
            "formId": item,
            "data": data,
        }))
    }

    fn action_set_grammatical_feature(&self) -> Result<Value, String> {
        let item = self.json["item"]
            .as_str()
            .ok_or("SetGrammaticalFeature: item not set")?;
        let features = &self.json["value"];
        let features_arr = features
            .as_array()
            .ok_or("SetGrammaticalFeature: value not an array")?;
        let data = serde_json::to_string(&json!({
            "grammaticalFeatures": features_arr
        }))
        .map_err(|e| format!("SetGrammaticalFeature: {:?}", e))?;
        Ok(json!({
            "action": "wbleditformelements",
            "formId": item,
            "data": data,
        }))
    }

    fn action_set_sense_gloss(&self) -> Result<Value, String> {
        let item = self.json["item"]
            .as_str()
            .ok_or("SetSenseGloss: item not set")?;
        let language = self.json["language"]
            .as_str()
            .ok_or("SetSenseGloss: language not set")?;
        let value = self.json["value"]
            .as_str()
            .ok_or("SetSenseGloss: value not set")?;
        let data = serde_json::to_string(&json!({
            "glosses": {
                language: {"language": language, "value": value}
            }
        }))
        .map_err(|e| format!("SetSenseGloss: {:?}", e))?;
        Ok(json!({
            "action": "wbleditsenseelements",
            "senseId": item,
            "data": data,
        }))
    }

    fn action_create_entity(&self) -> Result<Value, String> {
        let data = match &self.json["data"].as_object() {
            Some(_) => match serde_json::to_string(&self.json["data"]) {
                Ok(s) => s,
                _ => "{}".to_string(),
            },
            None => "{}".to_string(),
        };
        let new_type = match self.json["type"].as_str() {
            Some(t) => t,
            None => return Err("No type set".to_string()),
        };

        // Forms and senses use specialized API actions
        match new_type {
            "form" => {
                let item = self.json["item"].as_str().ok_or("ADD_FORM: item not set")?;
                Ok(json!({
                    "action": "wbladdform",
                    "lexemeId": item,
                    "data": data,
                }))
            }
            "sense" => {
                let item = self.json["item"]
                    .as_str()
                    .ok_or("ADD_SENSE: item not set")?;
                Ok(json!({
                    "action": "wbladdsense",
                    "lexemeId": item,
                    "data": data,
                }))
            }
            _ => Ok(json!({
                "action":"wbeditentity",
                "new":new_type,
                "data":data,
            })),
        }
    }

    fn action_merge_entities(&self) -> Result<Value, String> {
        self.is_valid_command()?;
        let item1 = match self.json["item1"].as_str() {
            Some(t) => t,
            None => return Err("item1 not set".to_string()),
        };
        let item2 = match self.json["item2"].as_str() {
            Some(t) => t,
            None => return Err("item2 not set".to_string()),
        };

        Ok(json!({
            "action":"wbmergeitems",
            "fromid":item1,
            "toid":item2,
            "ignoreconflicts":"description"
        }))
    }

    fn add_to_entity(&mut self, item: &Option<wikibase::Entity>) -> Result<Value, String> {
        // Lexeme commands that don't require loading an entity
        match self.json["what"].as_str() {
            Some("lemma") => return self.action_set_lemma(),
            Some("lexical_category") => return self.action_set_lexical_category(),
            Some("language") => return self.action_set_language(),
            Some("representation") => return self.action_set_form_representation(),
            Some("grammatical_feature") => return self.action_set_grammatical_feature(),
            Some("gloss") => return self.action_set_sense_gloss(),
            _ => {}
        }

        let item = item
            .as_ref()
            .ok_or("add_to_entity: item is None".to_string())?;
        match self.json["what"].as_str() {
            Some("label") => self.action_set_label(item),
            Some("alias") => self.action_add_alias(item),
            Some("description") => self.action_set_description(item),
            Some("sitelink") => self.action_set_sitelink(item),
            Some("statement") => self.action_add_statement(item),
            Some("qualifier") => self.action_add_qualifier(item),
            Some("sources") => self.action_add_sources(item),
            other => Err(format!("Bad 'what': '{:?}'", other)),
        }
    }

    fn remove_from_entity(&self, item: &Option<wikibase::Entity>) -> Result<Value, String> {
        let item = item
            .as_ref()
            .ok_or("remove_from_entity: item is None".to_string())?;
        match self.json["what"].as_str() {
            Some("statement") => {
                let statement_id = match self.get_statement_id(item)? {
                    Some(id) => id,
                    None => return Err("remove_statement: Statement not found".to_string()),
                };
                self.action_remove_statement(statement_id)
            }
            Some("sitelink") => self.action_remove_sitelink(item),
            Some("alias") => self.action_remove_alias(item),
            other => Err(format!("Bad 'what': '{:?}'", other)),
        }
    }

    pub fn get_action(&self) -> Result<String, String> {
        let cj = self.json["action"].clone();
        match cj.as_str() {
            None => Err("No action in command".to_string()),
            Some("") => Err("Empty action in command".to_string()),
            Some(s) => Ok(s.to_string()),
        }
    }

    pub fn action_to_execute(
        &mut self,
        main_item: &Option<wikibase::Entity>,
    ) -> Result<Value, String> {
        match self.get_action()?.as_str() {
            "add" => self.add_to_entity(main_item),
            "create" => self.action_create_entity(),
            "merge" => self.action_merge_entities(),
            "remove" => self.remove_from_entity(main_item),
            other => Err(format!("Unknown action '{}'", other)),
        }
    }

    fn is_same_datavalue(&self, dv1: &wikibase::DataValue, dv2: &Value) -> Option<bool> {
        static RE_TIME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("^(?P<a>[+-]{0,1})0*(?P<b>.+)$")
                .expect("QuickStatementsCommand::is_same_datavalue:RE_TIME does not compile")
        });

        if dv1.value_type().string_value() != dv2["type"].as_str()? {
            return Some(false);
        }

        let v2 = &dv2["value"];
        match dv1.value() {
            wikibase::Value::Coordinate(v) => Some(
                v.globe() == v2["globe"].as_str()?
                    && *v.latitude() == v2["latitude"].as_f64()?
                    && *v.longitude() == v2["longitude"].as_f64()?,
            ),
            wikibase::Value::MonoLingual(v) => {
                Some(v.language() == v2["language"].as_str()? && v.text() == v2["text"].as_str()?)
            }
            wikibase::Value::Entity(v) => Some(v.id() == v2["id"].as_str()?),
            wikibase::Value::Quantity(v) => {
                // A missing unit means "1" (unitless)
                let unit2 = v2["unit"].as_str().unwrap_or("1");
                Some(
                    *v.amount() == v2["amount"].as_str()?.parse::<f64>().ok()? && v.unit() == unit2,
                )
            }
            wikibase::Value::StringValue(v) => Some(*v == v2.as_str()?),
            wikibase::Value::Time(v) => {
                let t1 = RE_TIME.replace_all(v.time(), "$a$b");
                let t2 = RE_TIME.replace_all(v2["time"].as_str()?, "$a$b");
                // Only compare precision when the command datavalue carries one
                let same_precision = match v2["precision"].as_u64() {
                    Some(p) => *v.precision() == p,
                    None => true,
                };
                Some(
                    v.calendarmodel() == v2["calendarmodel"].as_str()?
                        && t1 == t2
                        && same_precision,
                )
            }
            wikibase::Value::EntitySchema(es) => Some(es.id() == v2["id"].as_str()?),
        }
    }

    fn get_prefixed_id(&self, s: &str) -> String {
        s.to_string() // TODO necessary?
    }

    fn get_snak_type_for_datavalue(&self, dv: &Value) -> Result<String, String> {
        // The datavalue type field is authoritative when present
        if let Some(t) = dv["type"].as_str() {
            let ret = match t {
                "novalue" => "novalue",
                "somevalue" => "somevalue",
                _ => "value",
            };
            return Ok(ret.to_string());
        }
        if dv["value"].as_object().is_some() {
            return Ok("value".to_string());
        }
        let ret = match &dv["value"].as_str() {
            Some("novalue") => "novalue",
            Some("somevalue") => "somevalue",
            Some(_) => "value",
            None => return Err(format!("Cannot determine snak type: {}", dv)),
        };
        Ok(ret.to_string())
    }

    fn get_statement_id(&self, item: &wikibase::Entity) -> Result<Option<String>, String> {
        // Try directly by statement ID, as string
        if let Some(id) = self.json["id"].as_str() {
            return Ok(Some(id.to_string()));
        }

        // No ID given, find the property
        let property = match self.json["property"].as_str() {
            Some(p) => p,
            None => {
                return Err(
                    "QuickStatementsCommand::get_statement_id: Property expected but not set"
                        .to_string(),
                )
            }
        };

        // Find the correct value for the property
        for claim in item.claims() {
            if claim.main_snak().property() != property {
                continue;
            }
            let dv = match claim.main_snak().data_value() {
                Some(dv) => dv,
                None => continue,
            };
            //println!("!!{:?} : {:?}", &dv, &datavalue);
            match self.is_same_datavalue(dv, &self.json["datavalue"]) {
                Some(b) => {
                    if b {
                        let id = claim
                            .id()
                            .ok_or(format!(
                                "QuickStatementsCommand::get_statement_id batch #{} command {:?}",
                                self.batch_id, self
                            ))?
                            .to_string();
                        //println!("Using statement ID '{}'", &id);
                        return Ok(Some(id));
                    }
                }
                None => continue,
            }
        }
        Ok(None)
    }

    fn check_prop(&self, s: &str) -> Result<String, String> {
        static RE_PROP: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"^P\d+$"#)
                .expect("QuickStatementsBot::check_prop:RE_PROP does not compile")
        });
        match RE_PROP.is_match(s) {
            true => Ok(s.to_string()),
            false => Err(format!("'{}' is not a property", s)),
        }
    }

    pub fn get_entity_id_option(&self, v: &Value) -> Option<String> {
        v.as_str()
            .map(|s| QuickStatementsCommand::fix_entity_id(s.to_string()))
    }

    pub fn fix_entity_id(id: String) -> String {
        static RE_STATEMENT_ID: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"\$.*$"#)
                .expect("QuickStatementsBot::fix_entity_id:RE_STATEMENT_ID does not compile")
        });
        RE_STATEMENT_ID.replace_all(&id, "").trim().to_uppercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_test_item() -> wikibase::Entity {
        wikibase::Entity::new_item(
            "Q12345".to_string(),
            vec![],
            vec![],
            vec![],
            vec![],
            None,
            false,
        )
    }

    #[test]
    fn check_prop() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(c.check_prop("P12345"), Ok("P12345".to_string()));
        assert_eq!(
            c.check_prop("xP12345"),
            Err("'xP12345' is not a property".to_string())
        );
    }

    #[test]
    fn get_entity_id_option() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(
            c.get_entity_id_option(&json!(" Q12345 ")),
            Some("Q12345".to_string())
        );
        assert_eq!(c.get_entity_id_option(&json!({})), None);
    }

    #[test]
    fn fix_entity_id() {
        assert_eq!(
            QuickStatementsCommand::fix_entity_id(" q12345  ".to_string()),
            "Q12345".to_string()
        );
        assert_eq!(
            QuickStatementsCommand::fix_entity_id(" q12345$foobar  ".to_string()),
            "Q12345".to_string()
        );
    }

    #[test]
    fn action_remove_statement() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(
            c.action_remove_statement("dummy_statement_id".to_string()),
            Ok(json!({"action":"wbremoveclaims","claim":"dummy_statement_id"}))
        );
    }

    #[test]
    fn already_done() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(c.already_done(), Ok(json!({"already_done":1})));
    }

    #[test]
    fn action_set_sitelink() {
        let c =
            QuickStatementsCommand::new_from_json(&json!({"site":"enwiki","value":"Jimbo_Wales"}));
        assert_eq!(
            c.action_set_sitelink(&empty_test_item()),
            Ok(json!({
                "action":"wbsetsitelink",
                "id":"Q12345",
                "linksite":"enwiki",
                "linktitle":"Jimbo_Wales",
            }))
        );
    }

    #[test]
    fn action_remove_sitelink() {
        let c = QuickStatementsCommand::new_from_json(&json!({"site":"enwiki"}));
        let mut item = empty_test_item();
        item.set_sitelink(wikibase::SiteLink::new("enwiki", "Jimbo_Wales", vec![]));
        assert_eq!(
            c.action_remove_sitelink(&item),
            Ok(json!({
                "action":"wbsetsitelink",
                "id":"Q12345",
                "linksite":"enwiki",
                "linktitle":"",
            }))
        );
    }

    #[test]
    fn action_set_label() {
        let c =
            QuickStatementsCommand::new_from_json(&json!({"language":"it","value":"Dummy text"}));
        assert_eq!(
            c.action_set_label(&empty_test_item()),
            Ok(json!({
                "action":"wbsetlabel",
                "id":"Q12345",
                "language":"it",
                "value":"Dummy text",
            }))
        );
    }

    #[test]
    fn action_set_description() {
        let c =
            QuickStatementsCommand::new_from_json(&json!({"language":"it","value":"Dummy text"}));
        assert_eq!(
            c.action_set_description(&empty_test_item()),
            Ok(json!({
                "action":"wbsetdescription",
                "id":"Q12345",
                "language":"it",
                "value":"Dummy text",
            }))
        );
    }

    #[test]
    fn action_add_alias() {
        let c =
            QuickStatementsCommand::new_from_json(&json!({"language":"it","value":"Dummy text"}));
        assert_eq!(
            c.action_add_alias(&empty_test_item()),
            Ok(json!({
                "action":"wbsetaliases",
                "id":"Q12345",
                "language":"it",
                "add":"Dummy text",
            }))
        );
    }

    #[test]
    fn action_remove_alias() {
        let c = QuickStatementsCommand::new_from_json(
            &json!({"language":"it","value":"test alias 1|test alias 2"}),
        );
        assert_eq!(
            c.action_remove_alias(&empty_test_item()),
            Ok(json!({
                "action":"wbsetaliases",
                "id":"Q12345",
                "language":"it",
                "remove":"test alias 1|test alias 2",
            }))
        );
    }

    #[test]
    fn action_create_entity_without_data() {
        let c = QuickStatementsCommand::new_from_json(&json!({"type":"item"}));
        assert_eq!(
            c.action_create_entity(),
            Ok(json!({"action":"wbeditentity","new":"item","data":"{}"}))
        );
    }

    #[test]
    fn action_create_entity_with_data() {
        let c = QuickStatementsCommand::new_from_json(&json!({"type":"item","data":{"k":"v"}}));
        assert_eq!(
            c.action_create_entity(),
            Ok(json!({"action":"wbeditentity","new":"item","data":"{\"k\":\"v\"}"}))
        );
    }

    #[test]
    fn action_merge_entities() {
        let c = QuickStatementsCommand::new_from_json(&json!({"item1":"Q123","item2":"Q456"}));
        assert_eq!(
            c.action_merge_entities(),
            Ok(json!({
                "action":"wbmergeitems",
                "fromid":"Q123",
                "toid":"Q456",
                "ignoreconflicts":"description"
            }))
        );
    }

    #[test]
    fn is_same_datavalue_coordinates() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let globe = "dummy_globe".to_string();
        assert!(c
            .is_same_datavalue(
                &wikibase::DataValue::new(
                    wikibase::DataValueType::GlobeCoordinate,
                    wikibase::Value::Coordinate(wikibase::Coordinate::new(
                        None,
                        globe.clone(),
                        0.123,
                        -0.456,
                        None
                    ))
                ),
                &json!({"type":"globecoordinate","value":{"globe":globe,"latitude":0.123,"longitude":-0.456}})
            )
            .unwrap());
    }

    #[test]
    fn is_same_datavalue_monolingualtext() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c
            .is_same_datavalue(
                &wikibase::DataValue::new(
                    wikibase::DataValueType::MonoLingualText,
                    wikibase::Value::MonoLingual(wikibase::MonoLingualText::new(
                        "dummy text",
                        "es"
                    ))
                ),
                &json!({"type":"monolingualtext","value":{"language":"es","text":"dummy text"}})
            )
            .unwrap());
    }

    #[test]
    fn is_same_datavalue_entity() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c
            .is_same_datavalue(
                &wikibase::DataValue::new(
                    wikibase::DataValueType::EntityId,
                    wikibase::Value::Entity(wikibase::EntityValue::new(
                        wikibase::EntityType::Item,
                        "Q12345"
                    ))
                ),
                &json!({"type":"wikibase-entityid","value":{"id":"Q12345"}})
            )
            .unwrap());
    }

    #[test]
    fn is_same_datavalue_string() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c
            .is_same_datavalue(
                &wikibase::DataValue::new(
                    wikibase::DataValueType::StringType,
                    wikibase::Value::StringValue("dummy string".to_string())
                ),
                &json!({"type":"string","value":"dummy string"})
            )
            .unwrap());
    }

    #[test]
    fn is_same_datavalue_quantity() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c
            .is_same_datavalue(
                &wikibase::DataValue::new(
                    wikibase::DataValueType::Quantity,
                    wikibase::Value::Quantity(wikibase::QuantityValue::new(
                        -123.45, None, "1", None
                    ))
                ),
                &json!({"type":"quantity","value":{"amount":"-123.45"}})
            )
            .unwrap());
    }

    #[test]
    fn is_same_datavalue_time() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let calendarmodel = "http://www.wikidata.org/entity/Q1985727";
        assert!(c
            .is_same_datavalue(
                &wikibase::DataValue::new(
                    wikibase::DataValueType::Time,
                    wikibase::Value::Time(wikibase::TimeValue::new(
                        0,0,calendarmodel,11,"+2019-06-06T00:00:00Z",0
                    ))
                ),
                &json!({"type":"time","value":{"time":"+0002019-06-06T00:00:00Z","calendarmodel":calendarmodel}})
            )
            .unwrap());
    }

    #[test]
    fn get_snak_type_for_datavalue() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(
            c.get_snak_type_for_datavalue(&json!({"value":{}})),
            Ok("value".to_string())
        );
        assert_eq!(
            c.get_snak_type_for_datavalue(&json!({"value":"novalue"})),
            Ok("novalue".to_string())
        );
        assert_eq!(
            c.get_snak_type_for_datavalue(&json!({"value":"somevalue"})),
            Ok("somevalue".to_string())
        );
        assert_eq!(
            c.get_snak_type_for_datavalue(&json!({"value":"foobar"})),
            Ok("value".to_string())
        );
        let dv = json!({"foo":"bar"});
        assert_eq!(
            c.get_snak_type_for_datavalue(&dv),
            Err(format!("Cannot determine snak type: {}", dv))
        );
    }

    #[test]
    fn from_row() {
        let row = (
            1_i64,
            2_i64,
            3_i64,
            r#"{"action":"add"}"#.to_string(),
            "INIT".to_string(),
            "some message".to_string(),
            "20230101120000".to_string(),
        );
        let cmd = QuickStatementsCommand::from_row(&row);
        assert_eq!(cmd.id, 1);
        assert_eq!(cmd.batch_id, 2);
        assert_eq!(cmd.num, 3);
        assert_eq!(cmd.json["action"], "add");
        assert_eq!(cmd.status, "INIT");
        assert_eq!(cmd.message, "some message");
        assert_eq!(cmd.ts_change, "20230101120000");
    }

    #[test]
    fn from_row_invalid_json() {
        let row = (
            1_i64,
            2_i64,
            3_i64,
            "not valid json".to_string(),
            "INIT".to_string(),
            "".to_string(),
            "".to_string(),
        );
        let cmd = QuickStatementsCommand::from_row(&row);
        assert_eq!(cmd.json, json!({}));
    }

    // Valid JSON that is not an object (e.g. "[]" from PHP's json_encode) must
    // also fall back to an empty object, or later `json["meta"][...] = ...`
    // assignments panic
    #[test]
    fn from_row_non_object_json() {
        for bad in ["[]", "\"foo\"", "42", "null"] {
            let row = (
                1_i64,
                2_i64,
                3_i64,
                bad.to_string(),
                "INIT".to_string(),
                "".to_string(),
                "".to_string(),
            );
            let cmd = QuickStatementsCommand::from_row(&row);
            assert_eq!(cmd.json, json!({}), "for input {}", bad);
        }
    }

    #[test]
    fn new_from_json_defaults() {
        let c = QuickStatementsCommand::new_from_json(&json!({"action":"add"}));
        assert_eq!(c.id, -1);
        assert_eq!(c.batch_id, -1);
        assert_eq!(c.num, -1);
        assert_eq!(c.status, "");
        assert_eq!(c.message, "");
        assert_eq!(c.ts_change, "");
        assert_eq!(c.json["action"], "add");
    }

    #[test]
    fn is_valid_command_ok() {
        let c = QuickStatementsCommand::new_from_json(&json!({"action":"add"}));
        assert!(c.is_valid_command().is_ok());
    }

    #[test]
    fn is_valid_command_not_object() {
        let c = QuickStatementsCommand::new_from_json(&json!("string"));
        assert!(c.is_valid_command().is_err());
    }

    #[test]
    fn get_action_ok() {
        let c = QuickStatementsCommand::new_from_json(&json!({"action":"add"}));
        assert_eq!(c.get_action(), Ok("add".to_string()));
    }

    #[test]
    fn get_action_missing() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c.get_action().is_err());
    }

    #[test]
    fn get_action_empty() {
        let c = QuickStatementsCommand::new_from_json(&json!({"action":""}));
        assert_eq!(c.get_action(), Err("Empty action in command".to_string()));
    }

    #[test]
    fn action_to_execute_create() {
        let mut c =
            QuickStatementsCommand::new_from_json(&json!({"action":"create","type":"item"}));
        let result = c.action_to_execute(&None);
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["action"], "wbeditentity");
    }

    #[test]
    fn action_to_execute_merge() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"action":"merge","item1":"Q1","item2":"Q2"}),
        );
        let result = c.action_to_execute(&None);
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["action"], "wbmergeitems");
    }

    #[test]
    fn action_to_execute_unknown_action() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({"action":"unknown_action"}));
        let result = c.action_to_execute(&None);
        assert!(result.is_err());
    }

    #[test]
    fn action_to_execute_add_label() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"label","language":"en","value":"Test Label"}),
        );
        let item = empty_test_item();
        let result = c.action_to_execute(&Some(item));
        assert!(result.is_ok());
        let r = result.unwrap();
        assert_eq!(r["action"], "wbsetlabel");
        assert_eq!(r["value"], "Test Label");
    }

    #[test]
    fn action_to_execute_add_description() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"description","language":"en","value":"Test Desc"}),
        );
        let item = empty_test_item();
        let result = c.action_to_execute(&Some(item));
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["action"], "wbsetdescription");
    }

    #[test]
    fn action_to_execute_add_alias() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"alias","language":"en","value":"Test Alias"}),
        );
        let item = empty_test_item();
        let result = c.action_to_execute(&Some(item));
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["action"], "wbsetaliases");
    }

    #[test]
    fn action_to_execute_remove_alias() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"action":"remove","what":"alias","language":"en","value":"Test Alias"}),
        );
        let item = empty_test_item();
        let result = c.action_to_execute(&Some(item)).unwrap();
        assert_eq!(result["action"], "wbsetaliases");
        assert_eq!(result["remove"], "Test Alias");
    }

    #[test]
    fn action_to_execute_add_sitelink() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"action":"add","what":"sitelink","site":"enwiki","value":"Test Page"}),
        );
        let item = empty_test_item();
        let result = c.action_to_execute(&Some(item));
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["action"], "wbsetsitelink");
    }

    #[test]
    fn action_to_execute_bad_what() {
        let mut c =
            QuickStatementsCommand::new_from_json(&json!({"action":"add","what":"nonsense"}));
        let item = empty_test_item();
        let result = c.action_to_execute(&Some(item));
        assert!(result.is_err());
    }

    #[test]
    fn action_set_label_already_done() {
        let mut item = empty_test_item();
        item.set_label(wikibase::LocaleString::new("en", "Existing Label"));
        let c = QuickStatementsCommand::new_from_json(
            &json!({"language":"en","value":"Existing Label"}),
        );
        assert_eq!(c.action_set_label(&item), Ok(json!({"already_done":1})));
    }

    #[test]
    fn action_set_label_missing_language() {
        let c = QuickStatementsCommand::new_from_json(&json!({"value":"Test"}));
        assert!(c.action_set_label(&empty_test_item()).is_err());
    }

    #[test]
    fn action_set_label_missing_value() {
        let c = QuickStatementsCommand::new_from_json(&json!({"language":"en"}));
        assert!(c.action_set_label(&empty_test_item()).is_err());
    }

    #[test]
    fn action_set_description_already_done() {
        let mut item = empty_test_item();
        item.set_description(wikibase::LocaleString::new("en", "Existing Desc"));
        let c = QuickStatementsCommand::new_from_json(
            &json!({"language":"en","value":"Existing Desc"}),
        );
        assert_eq!(
            c.action_set_description(&item),
            Ok(json!({"already_done":1}))
        );
    }

    #[test]
    fn action_set_description_missing_language() {
        let c = QuickStatementsCommand::new_from_json(&json!({"value":"Test"}));
        assert!(c.action_set_description(&empty_test_item()).is_err());
    }

    #[test]
    fn action_set_description_missing_value() {
        let c = QuickStatementsCommand::new_from_json(&json!({"language":"en"}));
        assert!(c.action_set_description(&empty_test_item()).is_err());
    }

    #[test]
    fn action_set_sitelink_already_done() {
        let mut item = empty_test_item();
        item.set_sitelink(wikibase::SiteLink::new("enwiki", "Test Page", vec![]));
        let c =
            QuickStatementsCommand::new_from_json(&json!({"site":"enwiki","value":"Test Page"}));
        assert_eq!(c.action_set_sitelink(&item), Ok(json!({"already_done":1})));
    }

    #[test]
    fn action_set_sitelink_already_done_underscores() {
        let mut item = empty_test_item();
        item.set_sitelink(wikibase::SiteLink::new("enwiki", "Test Page", vec![]));
        let c =
            QuickStatementsCommand::new_from_json(&json!({"site":"enwiki","value":"Test_Page"}));
        assert_eq!(c.action_set_sitelink(&item), Ok(json!({"already_done":1})));
    }

    #[test]
    fn action_set_sitelink_missing_site() {
        let c = QuickStatementsCommand::new_from_json(&json!({"value":"Page"}));
        assert!(c.action_set_sitelink(&empty_test_item()).is_err());
    }

    #[test]
    fn action_set_sitelink_missing_value() {
        let c = QuickStatementsCommand::new_from_json(&json!({"site":"enwiki"}));
        assert!(c.action_set_sitelink(&empty_test_item()).is_err());
    }

    #[test]
    fn action_create_entity_no_type() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c.action_create_entity().is_err());
    }

    #[test]
    fn action_merge_entities_missing_item1() {
        let c = QuickStatementsCommand::new_from_json(&json!({"item2":"Q456"}));
        assert!(c.action_merge_entities().is_err());
    }

    #[test]
    fn action_merge_entities_missing_item2() {
        let c = QuickStatementsCommand::new_from_json(&json!({"item1":"Q123"}));
        assert!(c.action_merge_entities().is_err());
    }

    #[test]
    fn action_merge_entities_not_object() {
        let c = QuickStatementsCommand::new_from_json(&json!("string"));
        assert!(c.action_merge_entities().is_err());
    }

    #[test]
    fn get_snak_type_for_datavalue_object() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(
            c.get_snak_type_for_datavalue(&json!({"value":{"key":"val"}})),
            Ok("value".to_string())
        );
    }

    #[test]
    fn get_snak_type_for_datavalue_null() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let dv = json!({"value": null});
        assert!(c.get_snak_type_for_datavalue(&dv).is_err());
    }

    #[test]
    fn check_prop_valid() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(c.check_prop("P1"), Ok("P1".to_string()));
        assert_eq!(c.check_prop("P999999"), Ok("P999999".to_string()));
    }

    #[test]
    fn check_prop_invalid_lowercase() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c.check_prop("p123").is_err());
    }

    #[test]
    fn check_prop_invalid_prefix() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c.check_prop("Q123").is_err());
    }

    #[test]
    fn check_prop_invalid_no_digits() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert!(c.check_prop("P").is_err());
    }

    #[test]
    fn get_entity_id_option_none_for_non_string() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(c.get_entity_id_option(&json!(123)), None);
        assert_eq!(c.get_entity_id_option(&json!(null)), None);
        assert_eq!(c.get_entity_id_option(&json!(true)), None);
    }

    #[test]
    fn fix_entity_id_no_statement_suffix() {
        assert_eq!(
            QuickStatementsCommand::fix_entity_id("Q42".to_string()),
            "Q42"
        );
    }

    #[test]
    fn fix_entity_id_with_statement_suffix() {
        assert_eq!(
            QuickStatementsCommand::fix_entity_id("Q42$some-guid".to_string()),
            "Q42"
        );
    }

    #[test]
    fn fix_entity_id_lowercase() {
        assert_eq!(
            QuickStatementsCommand::fix_entity_id("q42".to_string()),
            "Q42"
        );
    }

    fn state_with_last(last: &str) -> LastEntityState {
        LastEntityState {
            last: Some(last.to_string()),
            last_form: None,
            last_sense: None,
        }
    }

    #[test]
    fn insert_last_item_none_is_noop() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"item":"Q123","datavalue":{"type":"string","value":"test"}}),
        );
        c.insert_last_item_into_sources_and_qualifiers(&LastEntityState::default())
            .unwrap();
        // Item and datavalue are unchanged
        assert_eq!(c.json["item"], "Q123");
        assert_eq!(c.json["datavalue"]["type"], "string");
        assert_eq!(c.json["datavalue"]["value"], "test");
    }

    #[test]
    fn insert_last_item_replaces_item_last() {
        let mut c = QuickStatementsCommand::new_from_json(
            &json!({"item":"LAST","datavalue":{"type":"string","value":"test"}}),
        );
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("Q999"))
            .unwrap();
        assert_eq!(c.json["item"], "Q999");
    }

    #[test]
    fn insert_last_item_replaces_datavalue_last() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "item":"Q123",
            "datavalue":{"type":"wikibase-entityid","value":{"id":"LAST"}}
        }));
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("Q999"))
            .unwrap();
        assert_eq!(c.json["datavalue"]["value"]["id"], "Q999");
    }

    #[test]
    fn insert_last_item_replaces_qualifier_last() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "item":"Q123",
            "qualifier":{"value":{"type":"wikibase-entityid","value":{"id":"LAST"}}}
        }));
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("Q999"))
            .unwrap();
        assert_eq!(c.json["qualifier"]["value"]["value"]["id"], "Q999");
    }

    #[test]
    fn insert_last_item_replaces_sources_last() {
        // Sources use the {"prop","value"} wrapper shape, as emitted by the parser
        // and consumed by action_add_sources
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "item":"Q123",
            "sources":[{"prop":"P248","value":{"type":"wikibase-entityid","value":{"id":"LAST"}}}]
        }));
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("Q999"))
            .unwrap();
        assert_eq!(c.json["sources"][0]["value"]["value"]["id"], "Q999");
    }

    #[test]
    fn insert_last_item_does_not_replace_non_last() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "item":"Q123",
            "datavalue":{"type":"wikibase-entityid","value":{"id":"Q456"}}
        }));
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("Q999"))
            .unwrap();
        assert_eq!(c.json["datavalue"]["value"]["id"], "Q456");
    }

    #[test]
    fn insert_last_item_replaces_last_for_add_form() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "form",
            "item": "LAST",
            "data": {"representations":{"en":{"value":"waters","language":"en"}},"grammaticalFeatures":["Q146786"]}
        }));
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("L123"))
            .unwrap();
        assert_eq!(c.json["item"], "L123");
    }

    #[test]
    fn insert_last_item_replaces_last_for_add_sense() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "sense",
            "item": "LAST",
            "data": {"glosses":{"en":{"value":"transparent liquid","language":"en"}}}
        }));
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("L123"))
            .unwrap();
        assert_eq!(c.json["item"], "L123");
    }

    // Null qualifier/sources from DB must not pollute the command JSON or the API call
    #[test]
    fn null_qualifier_and_sources_are_preserved() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action":"add",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q45006"}},
            "item":"Q112239934",
            "new_statement":0,
            "property":"P170",
            "qualifier":{"value":null},
            "sources":null,
            "what":"statement"
        }));
        let _original = c.json.clone();
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("Q999"))
            .unwrap();
        // Item is not LAST, so nothing should change
        assert_eq!(c.json["item"], "Q112239934");
        // qualifier and sources must remain exactly as they were
        assert!(c.json["qualifier"]["value"].is_null());
        assert!(c.json["sources"].is_null());
        // Datavalue must not be modified (it's not LAST)
        assert_eq!(c.json["datavalue"]["value"]["id"], "Q45006");
        // The action result must be clean wbcreateclaim with no qualifier/source params
        let entity = empty_test_item();
        let action = c.action_add_statement(&entity).unwrap();
        assert_eq!(action["action"], "wbcreateclaim");
        assert!(action.get("qualifier").is_none());
        assert!(action.get("sources").is_none());
    }

    // Ensure that when qualifier/sources keys don't exist at all, they aren't created
    #[test]
    fn missing_qualifier_and_sources_not_injected() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action":"add",
            "item":"LAST",
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q5"}},
            "what":"statement"
        }));
        c.insert_last_item_into_sources_and_qualifiers(&state_with_last("Q999"))
            .unwrap();
        assert_eq!(c.json["item"], "Q999");
        // qualifier and sources keys must not have been created
        assert!(c.json.get("qualifier").is_none());
        assert!(c.json.get("sources").is_none());
    }

    // ========== LastEntityState tests ==========

    #[test]
    fn last_entity_state_encode_backward_compatible() {
        let s = LastEntityState {
            last: Some("Q123".into()),
            last_form: None,
            last_sense: None,
        };
        assert_eq!(s.encode(), "Q123");
    }

    #[test]
    fn last_entity_state_encode_with_form_and_sense() {
        let s = LastEntityState {
            last: Some("L100".into()),
            last_form: Some("L100-F1".into()),
            last_sense: Some("L100-S1".into()),
        };
        assert_eq!(s.encode(), "L100|L100-F1|L100-S1");
    }

    #[test]
    fn last_entity_state_encode_form_only() {
        let s = LastEntityState {
            last: Some("L100".into()),
            last_form: Some("L100-F1".into()),
            last_sense: None,
        };
        assert_eq!(s.encode(), "L100|L100-F1|");
    }

    #[test]
    fn last_entity_state_decode_plain() {
        let s = LastEntityState::decode("Q123");
        assert_eq!(s.last, Some("Q123".into()));
        assert_eq!(s.last_form, None);
        assert_eq!(s.last_sense, None);
    }

    #[test]
    fn last_entity_state_decode_pipe_delimited() {
        let s = LastEntityState::decode("L100|L100-F2|L100-S1");
        assert_eq!(s.last, Some("L100".into()));
        assert_eq!(s.last_form, Some("L100-F2".into()));
        assert_eq!(s.last_sense, Some("L100-S1".into()));
    }

    #[test]
    fn last_entity_state_decode_pipe_empty_parts() {
        let s = LastEntityState::decode("L100||L100-S1");
        assert_eq!(s.last, Some("L100".into()));
        assert_eq!(s.last_form, None);
        assert_eq!(s.last_sense, Some("L100-S1".into()));
    }

    #[test]
    fn last_entity_state_roundtrip() {
        let original = LastEntityState {
            last: Some("L200".into()),
            last_form: Some("L200-F3".into()),
            last_sense: Some("L200-S2".into()),
        };
        let decoded = LastEntityState::decode(&original.encode());
        assert_eq!(original.last, decoded.last);
        assert_eq!(original.last_form, decoded.last_form);
        assert_eq!(original.last_sense, decoded.last_sense);
    }

    #[test]
    fn last_entity_state_resolve() {
        let s = LastEntityState {
            last: Some("L100".into()),
            last_form: Some("L100-F1".into()),
            last_sense: Some("L100-S1".into()),
        };
        assert_eq!(s.resolve("LAST"), Some(&"L100".to_string()));
        assert_eq!(s.resolve("LAST_FORM"), Some(&"L100-F1".to_string()));
        assert_eq!(s.resolve("LAST_SENSE"), Some(&"L100-S1".to_string()));
        assert_eq!(s.resolve("Q123"), None);
    }

    // ========== LAST_FORM / LAST_SENSE resolution in insert_last_item ==========

    #[test]
    fn insert_last_form_replaces_item() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "statement",
            "item": "LAST_FORM",
            "property": "P31",
            "datavalue": {"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q5"}}
        }));
        let state = LastEntityState {
            last: Some("L100".into()),
            last_form: Some("L100-F1".into()),
            last_sense: None,
        };
        c.insert_last_item_into_sources_and_qualifiers(&state)
            .unwrap();
        assert_eq!(c.json["item"], "L100-F1");
    }

    #[test]
    fn insert_last_sense_replaces_item() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "gloss",
            "item": "LAST_SENSE",
            "language": "fr",
            "value": "liquide"
        }));
        let state = LastEntityState {
            last: Some("L100".into()),
            last_form: None,
            last_sense: Some("L100-S1".into()),
        };
        c.insert_last_item_into_sources_and_qualifiers(&state)
            .unwrap();
        assert_eq!(c.json["item"], "L100-S1");
    }

    #[test]
    fn insert_last_form_replaces_datavalue() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "item": "Q123",
            "datavalue": {"type":"wikibase-entityid","value":{"id":"LAST_FORM"}}
        }));
        let state = LastEntityState {
            last: Some("L100".into()),
            last_form: Some("L100-F2".into()),
            last_sense: None,
        };
        c.insert_last_item_into_sources_and_qualifiers(&state)
            .unwrap();
        assert_eq!(c.json["datavalue"]["value"]["id"], "L100-F2");
    }

    #[test]
    fn action_add_statement_no_property() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}}
        }));
        let result = c.action_add_statement(&empty_test_item());
        assert!(result.is_err());
    }

    #[test]
    fn action_add_statement_ok() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}}
        }));
        let result = c.action_add_statement(&empty_test_item());
        assert!(result.is_ok());
        let r = result.unwrap();
        assert_eq!(r["action"], "wbcreateclaim");
        assert_eq!(r["property"], "P31");
        assert_eq!(r["entity"], "Q12345");
    }

    #[test]
    fn action_add_qualifier_no_statement() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}},
            "qualifier":{"prop":"P585","value":{"type":"time","value":{"time":"+2020-01-01T00:00:00Z","calendarmodel":"http://www.wikidata.org/entity/Q1985727"}}}
        }));
        let result = c.action_add_qualifier(&empty_test_item());
        assert!(result.is_err());
    }

    #[test]
    fn action_add_sources_no_statement() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}},
            "sources":[{"prop":"P248","value":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q36578"}}}]
        }));
        let result = c.action_add_sources(&empty_test_item());
        assert!(result.is_err());
    }

    #[test]
    fn action_remove_sitelink_restores_value() {
        let c = QuickStatementsCommand::new_from_json(
            &json!({"site":"enwiki","value":"Original Title"}),
        );
        let mut item = empty_test_item();
        item.set_sitelink(wikibase::SiteLink::new("enwiki", "Some Page", vec![]));
        let _ = c.action_remove_sitelink(&item);
        // The original value should be restored after the call
        assert_eq!(c.json["value"], "Original Title");
    }

    #[test]
    fn is_same_datavalue_different_types() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::StringType,
                wikibase::Value::StringValue("test".to_string()),
            ),
            &json!({"type":"quantity","value":{"amount":"42"}}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn is_same_datavalue_string_mismatch() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::StringType,
                wikibase::Value::StringValue("hello".to_string()),
            ),
            &json!({"type":"string","value":"world"}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn is_same_datavalue_entity_mismatch() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::EntityId,
                wikibase::Value::Entity(wikibase::EntityValue::new(
                    wikibase::EntityType::Item,
                    "Q1",
                )),
            ),
            &json!({"type":"wikibase-entityid","value":{"id":"Q2"}}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn is_same_datavalue_quantity_mismatch() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::Quantity,
                wikibase::Value::Quantity(wikibase::QuantityValue::new(42.0, None, "1", None)),
            ),
            &json!({"type":"quantity","value":{"amount":"99"}}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn is_same_datavalue_time_different_calendar() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let calendarmodel = "http://www.wikidata.org/entity/Q1985727";
        let other_calendar = "http://www.wikidata.org/entity/Q1985786";
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::Time,
                wikibase::Value::Time(wikibase::TimeValue::new(
                    0,
                    0,
                    calendarmodel,
                    11,
                    "+2019-06-06T00:00:00Z",
                    0,
                )),
            ),
            &json!({"type":"time","value":{"time":"+2019-06-06T00:00:00Z","calendarmodel":other_calendar}}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn is_same_datavalue_coordinate_mismatch() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let globe = "http://www.wikidata.org/entity/Q2";
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::GlobeCoordinate,
                wikibase::Value::Coordinate(wikibase::Coordinate::new(
                    None,
                    globe.to_string(),
                    1.0,
                    2.0,
                    None,
                )),
            ),
            &json!({"type":"globecoordinate","value":{"globe":globe,"latitude":3.0,"longitude":4.0}}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn is_same_datavalue_monolingual_mismatch() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::MonoLingualText,
                wikibase::Value::MonoLingual(wikibase::MonoLingualText::new("hello", "en")),
            ),
            &json!({"type":"monolingualtext","value":{"language":"en","text":"world"}}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn get_prefixed_id() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(c.get_prefixed_id("Q42"), "Q42".to_string());
        assert_eq!(c.get_prefixed_id("P123"), "P123".to_string());
    }

    #[test]
    fn get_statement_id_from_json_id() {
        let c = QuickStatementsCommand::new_from_json(&json!({"id":"Q42$some-guid-here"}));
        let result = c.get_statement_id(&empty_test_item());
        assert_eq!(result, Ok(Some("Q42$some-guid-here".to_string())));
    }

    #[test]
    fn get_statement_id_no_property() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.get_statement_id(&empty_test_item());
        assert!(result.is_err());
    }

    #[test]
    fn get_statement_id_no_match() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}}
        }));
        let result = c.get_statement_id(&empty_test_item());
        assert_eq!(result, Ok(None));
    }

    #[test]
    fn action_add_alias_missing_language() {
        let c = QuickStatementsCommand::new_from_json(&json!({"value":"Test"}));
        assert!(c.action_add_alias(&empty_test_item()).is_err());
    }

    #[test]
    fn action_add_alias_missing_value() {
        let c = QuickStatementsCommand::new_from_json(&json!({"language":"en"}));
        assert!(c.action_add_alias(&empty_test_item()).is_err());
    }

    #[test]
    fn action_remove_statement_from_entity() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action":"remove",
            "what":"statement",
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}}
        }));
        // No matching statement on the empty item
        let result = c.remove_from_entity(&Some(empty_test_item()));
        assert!(result.is_err());
    }

    #[test]
    fn action_remove_bad_what() {
        let c = QuickStatementsCommand::new_from_json(&json!({"action":"remove","what":"label"}));
        let result = c.remove_from_entity(&Some(empty_test_item()));
        assert!(result.is_err());
    }

    // ========== Lexeme command action tests ==========

    #[test]
    fn action_set_lemma() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "lemma",
            "item": "L123",
            "language": "en",
            "value": "water"
        }));
        let result = c.action_set_lemma().unwrap();
        assert_eq!(result["action"], "wbeditentity");
        assert_eq!(result["id"], "L123");
        let data: serde_json::Value =
            serde_json::from_str(result["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["lemmas"]["en"]["value"], "water");
    }

    #[test]
    fn action_set_lexical_category() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "lexical_category",
            "item": "L123",
            "value": "Q1084"
        }));
        let result = c.action_set_lexical_category().unwrap();
        assert_eq!(result["action"], "wbeditentity");
        assert_eq!(result["id"], "L123");
        let data: serde_json::Value =
            serde_json::from_str(result["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["lexicalCategory"], "Q1084");
    }

    #[test]
    fn action_set_language() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "language",
            "item": "L123",
            "value": "Q7725"
        }));
        let result = c.action_set_language().unwrap();
        assert_eq!(result["action"], "wbeditentity");
        assert_eq!(result["id"], "L123");
        let data: serde_json::Value =
            serde_json::from_str(result["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["language"], "Q7725");
    }

    #[test]
    fn action_set_form_representation() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "representation",
            "item": "L123-F1",
            "language": "en",
            "value": "running"
        }));
        let result = c.action_set_form_representation().unwrap();
        assert_eq!(result["action"], "wbleditformelements");
        assert_eq!(result["formId"], "L123-F1");
        let data: serde_json::Value =
            serde_json::from_str(result["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["representations"]["en"]["value"], "running");
    }

    #[test]
    fn action_set_grammatical_feature() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "grammatical_feature",
            "item": "L123-F1",
            "value": ["Q1", "Q2", "Q3"]
        }));
        let result = c.action_set_grammatical_feature().unwrap();
        assert_eq!(result["action"], "wbleditformelements");
        assert_eq!(result["formId"], "L123-F1");
        let data: serde_json::Value =
            serde_json::from_str(result["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["grammaticalFeatures"], json!(["Q1", "Q2", "Q3"]));
    }

    #[test]
    fn action_set_sense_gloss() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "gloss",
            "item": "L123-S1",
            "language": "en",
            "value": "act of running"
        }));
        let result = c.action_set_sense_gloss().unwrap();
        assert_eq!(result["action"], "wbleditsenseelements");
        assert_eq!(result["senseId"], "L123-S1");
        let data: serde_json::Value =
            serde_json::from_str(result["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["glosses"]["en"]["value"], "act of running");
    }

    #[test]
    fn action_to_execute_add_form() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "form",
            "item": "L123",
            "data": {"representations": {"en": {"language": "en", "value": "running"}}}
        }));
        let result = c.action_to_execute(&None).unwrap();
        assert_eq!(result["action"], "wbladdform");
    }

    #[test]
    fn action_to_execute_add_sense() {
        let mut c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "sense",
            "item": "L123",
            "data": {"glosses": {"en": {"language": "en", "value": "liquid"}}}
        }));
        let result = c.action_to_execute(&None).unwrap();
        assert_eq!(result["action"], "wbladdsense");
    }

    #[test]
    fn action_create_lexeme() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "lexeme",
            "data": {
                "language": "Q7725",
                "lexicalCategory": "Q1084",
                "lemmas": {"en": {"language": "en", "value": "water"}}
            }
        }));
        let result = c.action_create_entity().unwrap();
        assert_eq!(result["action"], "wbeditentity");
        assert_eq!(result["new"], "lexeme");
    }

    #[test]
    fn action_create_property() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "property",
            "data": {"datatype": "string"}
        }));
        let result = c.action_create_entity().unwrap();
        assert_eq!(result["action"], "wbeditentity");
        assert_eq!(result["new"], "property");
    }

    #[test]
    fn action_create_form_via_create() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "form",
            "item": "L123",
            "data": {"representations": {"en": {"language": "en", "value": "running"}}}
        }));
        let result = c.action_create_entity().unwrap();
        assert_eq!(result["action"], "wbladdform");
        assert_eq!(result["lexemeId"], "L123");
    }

    #[test]
    fn action_create_sense_via_create() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "create",
            "type": "sense",
            "item": "L123",
            "data": {"glosses": {"en": {"language": "en", "value": "liquid"}}}
        }));
        let result = c.action_create_entity().unwrap();
        assert_eq!(result["action"], "wbladdsense");
        assert_eq!(result["lexemeId"], "L123");
    }

    #[test]
    fn action_novalue_statement() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "statement",
            "item": "Q123",
            "property": "P456",
            "datavalue": {"type": "novalue", "value": "novalue"}
        }));
        let snak_type = c.get_snak_type_for_datavalue(&c.json["datavalue"]).unwrap();
        assert_eq!(snak_type, "novalue");
    }

    #[test]
    fn action_somevalue_statement() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "action": "add",
            "what": "statement",
            "item": "Q123",
            "property": "P456",
            "datavalue": {"type": "somevalue", "value": "somevalue"}
        }));
        let snak_type = c.get_snak_type_for_datavalue(&c.json["datavalue"]).unwrap();
        assert_eq!(snak_type, "somevalue");
    }

    // The API rejects a value parameter unless snaktype is "value"
    #[test]
    fn action_add_statement_novalue_omits_value() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "property":"P31",
            "datavalue":{"type":"novalue","value":"novalue"}
        }));
        let result = c.action_add_statement(&empty_test_item()).unwrap();
        assert_eq!(result["action"], "wbcreateclaim");
        assert_eq!(result["snaktype"], "novalue");
        assert!(result.get("value").is_none());
    }

    #[test]
    fn action_add_statement_value_included_for_value_snak() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}}
        }));
        let result = c.action_add_statement(&empty_test_item()).unwrap();
        assert_eq!(result["snaktype"], "value");
        assert!(result["value"].is_string());
    }

    // "!P123"-style commands force a new statement even if an identical one exists
    #[test]
    fn action_add_statement_forced_new() {
        let base = json!({
            "id":"Q12345$some-guid",
            "property":"P31",
            "datavalue":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q42"}}
        });

        // Without the flag, the existing statement (found via id) means already_done
        let c = QuickStatementsCommand::new_from_json(&base);
        assert_eq!(
            c.action_add_statement(&empty_test_item()),
            Ok(json!({"already_done":1}))
        );

        // With the flag, a new statement is created regardless
        let mut forced = base.clone();
        forced["new_statement"] = json!(1);
        let c = QuickStatementsCommand::new_from_json(&forced);
        let result = c.action_add_statement(&empty_test_item()).unwrap();
        assert_eq!(result["action"], "wbcreateclaim");
    }

    // Snaktype must come from the datavalue at qualifier.value, not the qualifier itself
    #[test]
    fn action_add_qualifier_novalue_snaktype() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "id":"Q12345$some-guid",
            "qualifier":{"prop":"P585","value":{"type":"novalue","value":"novalue"}}
        }));
        let result = c.action_add_qualifier(&empty_test_item()).unwrap();
        assert_eq!(result["action"], "wbsetqualifier");
        assert_eq!(result["snaktype"], "novalue");
        assert!(result.get("value").is_none());
    }

    #[test]
    fn action_add_qualifier_value_snaktype() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "id":"Q12345$some-guid",
            "qualifier":{"prop":"P585","value":{"type":"string","value":"foo"}}
        }));
        let result = c.action_add_qualifier(&empty_test_item()).unwrap();
        assert_eq!(result["snaktype"], "value");
        assert_eq!(result["value"], "\"foo\"");
    }

    #[test]
    fn action_add_sources_novalue_snaktype() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "id":"Q12345$some-guid",
            "sources":[{"prop":"P248","value":{"type":"novalue","value":"novalue"}}]
        }));
        let result = c.action_add_sources(&empty_test_item()).unwrap();
        assert_eq!(result["action"], "wbsetreference");
        let snaks: serde_json::Value =
            serde_json::from_str(result["snaks"].as_str().unwrap()).unwrap();
        assert_eq!(snaks["P248"][0]["snaktype"], "novalue");
        assert!(snaks["P248"][0].get("datavalue").is_none());
    }

    #[test]
    fn action_add_sources_value_snaktype() {
        let c = QuickStatementsCommand::new_from_json(&json!({
            "id":"Q12345$some-guid",
            "sources":[{"prop":"P248","value":{"type":"wikibase-entityid","value":{"entity-type":"item","id":"Q36578"}}}]
        }));
        let result = c.action_add_sources(&empty_test_item()).unwrap();
        let snaks: serde_json::Value =
            serde_json::from_str(result["snaks"].as_str().unwrap()).unwrap();
        assert_eq!(snaks["P248"][0]["snaktype"], "value");
        assert_eq!(snaks["P248"][0]["datavalue"]["value"]["id"], "Q36578");
    }

    // A typed datavalue whose string value is literally "novalue" is still a value snak
    #[test]
    fn get_snak_type_respects_type_field() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        assert_eq!(
            c.get_snak_type_for_datavalue(&json!({"type":"string","value":"novalue"})),
            Ok("value".to_string())
        );
        // A novalue datavalue without a value key (PHP shape) is still detected
        assert_eq!(
            c.get_snak_type_for_datavalue(&json!({"type":"novalue"})),
            Ok("novalue".to_string())
        );
    }

    #[test]
    fn action_remove_sitelink_absent_already_done() {
        let c = QuickStatementsCommand::new_from_json(&json!({"site":"enwiki","value":"Foo"}));
        // Item has no enwiki sitelink: removal is a no-op, not an API error
        assert_eq!(
            c.action_remove_sitelink(&empty_test_item()),
            Ok(json!({"already_done":1}))
        );
    }

    #[test]
    fn is_same_datavalue_quantity_unit_mismatch() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::Quantity,
                wikibase::Value::Quantity(wikibase::QuantityValue::new(
                    100.0,
                    None,
                    "http://www.wikidata.org/entity/Q11573",
                    None,
                )),
            ),
            &json!({"type":"quantity","value":{"amount":"100","unit":"http://www.wikidata.org/entity/Q3710"}}),
        );
        assert_eq!(result, Some(false));
    }

    #[test]
    fn is_same_datavalue_quantity_unit_match() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::Quantity,
                wikibase::Value::Quantity(wikibase::QuantityValue::new(
                    100.0,
                    None,
                    "http://www.wikidata.org/entity/Q11573",
                    None,
                )),
            ),
            &json!({"type":"quantity","value":{"amount":"100","unit":"http://www.wikidata.org/entity/Q11573"}}),
        );
        assert_eq!(result, Some(true));
    }

    #[test]
    fn is_same_datavalue_time_precision_mismatch() {
        let c = QuickStatementsCommand::new_from_json(&json!({}));
        let calendarmodel = "http://www.wikidata.org/entity/Q1985727";
        let result = c.is_same_datavalue(
            &wikibase::DataValue::new(
                wikibase::DataValueType::Time,
                wikibase::Value::Time(wikibase::TimeValue::new(
                    0,
                    0,
                    calendarmodel,
                    11,
                    "+2019-01-01T00:00:00Z",
                    0,
                )),
            ),
            &json!({"type":"time","value":{"time":"+2019-01-01T00:00:00Z","calendarmodel":calendarmodel,"precision":9}}),
        );
        assert_eq!(result, Some(false));
    }
}
