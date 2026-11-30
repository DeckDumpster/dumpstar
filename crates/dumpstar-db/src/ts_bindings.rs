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

#[test_id(t41tmmt)]
#[test]
fn the_typescript_bindings_are_exported() {
    export_all!(
        crate::batches::Batch,
        crate::batches::NewBatch,
        crate::batches::BatchDetail,
        crate::binder::BinderSetInfo,
        crate::binder::SlotPrinting,
        crate::binder::BinderSlot,
        crate::binder::BinderPage,
        crate::binders::Binder,
        crate::binders::NewBinder,
        crate::binders::BinderEdit,
        crate::cards::Card,
        crate::cards::PrintingInfo,
        crate::cards::CardDetail,
        crate::cards::PricePoint,
        crate::cards::PriceSeries,
        crate::collection::CollectionEntry,
        crate::collection::NewCopy,
        crate::collection::CopyEdit,
        crate::collection::CollectionRow,
        crate::conditions::Condition,
        crate::deck_groups::DeckGroup,
        crate::deck_groups::NewDeckGroup,
        crate::deck_groups::DeckGroupEdit,
        crate::decks::Deck,
        crate::decks::NewDeck,
        crate::decks::DeckEdit,
        crate::import::ResolvedRow,
        crate::import::UnmatchedRow,
        crate::import::ResolutionReport,
        crate::import::CommitResult,
        crate::import::SkippedRow,
        crate::import::CombinedReport,
        crate::import::CombinedCommitResult,
        crate::manual_prices::ManualPrice,
        crate::manual_prices::NewManualPrice,
        crate::orders::Order,
        crate::orders::NewOrder,
        crate::orders::OrderLine,
        crate::orders::OrderDetail,
        crate::precons::Precon,
        crate::sealed::SealedProduct,
        crate::sealed::SealedEntry,
        crate::sealed::NewSealed,
        crate::sealed::SealedEdit,
        crate::sealed_import::ResolvedSealedRow,
        crate::sealed_import::UnmatchedSealedRow,
        crate::sealed_import::SealedResolutionReport,
        crate::sealed_import::SealedCommitResult,
        crate::search::CopySummary,
        crate::search::SearchRow,
        crate::search::SearchPage,
        crate::search_meta::RarityMark,
        crate::sets::SetSummary,
        crate::sets::RarityCount,
        crate::sets::CardCopyCount,
        crate::sets::SetAnalytics,
        crate::unresolved::UnresolvedRow,
        crate::user_printings::UserPrinting,
        crate::user_printings::NewUserPrinting,
        crate::value_history::ValuePoint,
        crate::value_history::ValueSeries,
        crate::wishlist::WishlistEntry,
        crate::wishlist::NewWish,
        crate::wishlist::WishEdit,
    );
}
