//! Writes the TypeScript bindings under `TS_RS_EXPORT_DIR` (`.cargo/config.toml`). A new
//! binding type is listed here, not marked `#[ts(export)]`: the test that attribute
//! generates has no id, so `dumpstar-ci-deny` refuses it. It also refuses
//! a `derive(TS)` type in this crate that is left off the list.

use ts_rs::TS;

macro_rules! export_all {
    ($($t:ty),+ $(,)?) => {
        $(<$t as TS>::export_all()
            .unwrap_or_else(|e| panic!("export {}: {e}", stringify!($t)));)+
    };
}

#[test_id(tfcs2vx)]
#[test]
fn the_typescript_bindings_are_exported() {
    export_all!(
        crate::routes::backup::BackupStatus,
        crate::routes::binders::BinderDetail,
        crate::routes::collection::BulkAdded,
        crate::routes::collection::BulkDeleted,
        crate::routes::deck_groups::GroupDetail,
        crate::routes::decks::DeckDetail,
        crate::routes::import::UnresolvedResolveResult,
        crate::routes::search::KeywordInfo,
        crate::routes::search::FlagInfo,
        crate::routes::search::SearchVocabulary,
        crate::routes::user_printings::CreateMissingVariant,
        crate::routes::user_printings::CreateMissingVariantResult,
    );
}
