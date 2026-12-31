//! The two live upstream adapters over [`CatalogSource`]: the official API
//! (a catalog crawl, at most one a day, whole each time) and tcgcsv
//! (prices, once per tcgcsv refresh). They only fetch: every response is
//! landed verbatim before [`crate::apply`] parses it.
//!
//! Each ends with a marker payload that advances its resume point. The apply
//! step runs payloads in order, so a crash half way leaves the marker unwritten
//! and the next run starts again from the old point.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::card_database;
use crate::error::{CatalogError, Result};
use crate::fetch::Fetch;
use crate::official;
use crate::source::{CatalogSource, RawPayload};
use crate::tcgcsv::{self, CATEGORY};

/// The API the public card page itself reads.
pub const OFFICIAL_BASE: &str = "https://back.starwarsunlimited.com";
/// Where the official API was until 2026-12-14: only landed nights are read
/// from it, by URL.
pub const LEGACY_OFFICIAL_BASE: &str = "https://admin.starwarsunlimited.com";
pub const TCGCSV_BASE: &str = "https://tcgcsv.com";

pub const SRC_OFFICIAL: &str = "official";
pub const SRC_OFFICIAL_CRAWL: &str = "official-crawl";
pub const SRC_GROUPS: &str = "tcgcsv-groups";
pub const SRC_PRODUCTS: &str = "tcgcsv-products";
pub const SRC_PRICES: &str = "tcgcsv-prices";
pub const SRC_LAST_UPDATED: &str = "tcgcsv-last-updated";

pub const KEY_OFFICIAL_SINCE: &str = "official.updated_since";
pub const KEY_OFFICIAL_CRAWLED_ON: &str = "official.crawled_on";
pub const KEY_TCGCSV_LAST_UPDATED: &str = "tcgcsv.last_updated";

#[derive(Serialize, Deserialize)]
pub struct CrawlMarker {
    pub updated_since: Option<String>,
    pub crawled_on: String,
}

/// Which of the official API's two card lists a crawl asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficialRoute {
    /// The public list the card page reads.
    CardList,
    /// The old `/api/cards`, for replaying a night landed from it.
    Legacy,
}

/// Records per page of each of the card list's three groups.
pub const CARD_LIST_PAGE_SIZE: u32 = 500;

pub struct OfficialSource<'a> {
    pub http: &'a dyn Fetch,
    pub base: String,
    pub route: OfficialRoute,
    pub crawled_on: Option<String>,
    /// Today, UTC, `YYYY-MM-DD`.
    pub today: String,
}

impl OfficialSource<'_> {
    fn route_url(&self) -> String {
        let base = self.base.trim_end_matches('/');
        match self.route {
            OfficialRoute::CardList => format!("{base}/api/card-database/cards"),
            OfficialRoute::Legacy => format!("{base}/api/cards"),
        }
    }

    pub fn page_url(&self, page: u32) -> String {
        match self.route {
            // `printingType=all`: without it the list holds one printing a card.
            // Sorted by id, so a card added mid-crawl cannot shift the pages.
            OfficialRoute::CardList => format!(
                "{}?locale=en&filters%5BprintingType%5D=all&sort=id&limit={CARD_LIST_PAGE_SIZE}&page={page}",
                self.route_url()
            ),
            OfficialRoute::Legacy => format!(
                "{}?locale=en&pagination[pageSize]={}&pagination[page]={page}&sort[0]=id:asc\
                 &populate[0]=expansion&populate[1]=variantTypes&populate[2]=rarity",
                self.route_url(),
                official::PAGE_SIZE
            ),
        }
    }
}

impl CatalogSource for OfficialSource<'_> {
    fn fetch(&self) -> Result<Vec<RawPayload>> {
        if self.crawled_on.as_deref() == Some(self.today.as_str()) {
            return Ok(vec![]);
        }
        let mut out = Vec::new();
        let mut max: Option<String> = None;
        let mut uids = BTreeSet::new();
        let mut new_ids = Vec::new();
        let mut page = 1;
        loop {
            let url = self.page_url(page);
            let bytes = self.http.get(&url)?;
            let parsed = official::parse_page(&bytes)?;
            if self.route == OfficialRoute::CardList {
                let root = serde_json::from_slice(&bytes)?;
                uids.extend(card_database::card_uids(&root));
                new_ids.extend(card_database::new_ids(&root));
            }
            if let Some(u) = parsed.max_updated_at
                && max.as_ref().is_none_or(|m| &u > m)
            {
                max = Some(u);
            }
            let count = parsed.page_count;
            out.push(RawPayload {
                source: SRC_OFFICIAL.into(),
                url,
                bytes,
                as_of: None,
            });
            if page >= count {
                break;
            }
            page += 1;
        }
        // A printing with no `cardUid` is stored under the list's own id, which
        // must not name a printing that already has one.
        if let Some(id) = new_ids.iter().find(|id| uids.contains(*id)) {
            return Err(CatalogError::Source(format!(
                "refusing the crawl: the new id {id} is another printing's cardUid"
            )));
        }
        let marker = CrawlMarker {
            updated_since: max,
            crawled_on: self.today.clone(),
        };
        out.push(RawPayload {
            source: SRC_OFFICIAL_CRAWL.into(),
            url: format!("{}#crawl", self.route_url()),
            bytes: serde_json::to_vec(&marker)?,
            as_of: Some(self.today.clone()),
        });
        Ok(out)
    }
}

pub struct TcgcsvSource<'a> {
    pub http: &'a dyn Fetch,
    pub base: String,
    pub last_updated: Option<String>,
}

impl CatalogSource for TcgcsvSource<'_> {
    fn fetch(&self) -> Result<Vec<RawPayload>> {
        let base = self.base.trim_end_matches('/');
        let stamp_url = format!("{base}/last-updated.txt");
        let stamp_bytes = self.http.get(&stamp_url)?;
        let stamp = String::from_utf8_lossy(&stamp_bytes).trim().to_string();
        let day = tcgcsv::stamp_day(&stamp)
            .ok_or_else(|| CatalogError::Source(format!("last-updated.txt unreadable: {stamp:?}")))?
            .to_string();
        if self.last_updated.as_deref() == Some(stamp.as_str()) {
            return Ok(vec![]);
        }
        let mut out = Vec::new();
        let groups_url = format!("{base}/tcgplayer/{CATEGORY}/groups");
        let groups_bytes = self.http.get(&groups_url)?;
        let groups = tcgcsv::parse_groups(&groups_bytes)?;
        out.push(RawPayload {
            source: SRC_GROUPS.into(),
            url: groups_url,
            bytes: groups_bytes,
            as_of: Some(day.clone()),
        });
        for g in groups {
            for (source, leaf) in [(SRC_PRODUCTS, "products"), (SRC_PRICES, "prices")] {
                let url = format!("{base}/tcgplayer/{CATEGORY}/{}/{leaf}", g.group_id);
                out.push(RawPayload {
                    source: source.into(),
                    bytes: self.http.get(&url)?,
                    url,
                    as_of: Some(day.clone()),
                });
            }
        }
        out.push(RawPayload {
            source: SRC_LAST_UPDATED.into(),
            url: stamp_url,
            bytes: stamp_bytes,
            as_of: Some(day),
        });
        Ok(out)
    }
}
