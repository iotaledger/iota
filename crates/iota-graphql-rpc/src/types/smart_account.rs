// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use async_graphql::{
    connection::{Connection, CursorType, Edge},
    *,
};
use diesel::{
    ExpressionMethods, JoinOnDsl, QueryDsl, SelectableHelper,
    dsl::{Eq, InnerJoinQuerySource},
};
use iota_indexer::{
    models::{objects::StoredObject, smart_account_keys::StoredSmartAccountKey},
    schema::{objects, smart_account_keys},
};
use serde::{Deserialize, Serialize};

use crate::{
    consistency::{Checkpointed, LiveCursor, UNAVAILABLE_CHECKPOINT_SEQUENCE_NUMBER},
    data::{self, Db, QueryExecutor},
    error::Error,
    types::{
        cursor::{self, Page, Paginated, Target},
        digest::Digest,
        move_object::MoveObject,
        object::Object,
    },
};

/// Selects the `SmartAccount`s by the public key attached to them.
#[derive(InputObject, Debug, Clone)]
pub(crate) struct SmartAccountFilter {
    /// The hash of the public key, Base58 encoded:
    /// blake2b256(scheme flag || raw public key bytes).
    pub key_id: Digest,
}

pub(crate) type Cursor = cursor::BcsCursor<SmartAccountCursor>;

/// The cursor returned for each `SmartAccount` in a page.
/// It contains no checkpoint, since the page is always a live view.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub(crate) struct SmartAccountCursor {
    #[serde(rename = "a")]
    account_id: Vec<u8>,
}

/// A key row with the account it is attached to.
type KeyWithAccount = (StoredSmartAccountKey, StoredObject);

/// The key table joined with `objects` on the account id, so that a key row
/// whose account is not written yet is not part of a page.
type Source = InnerJoinQuerySource<
    smart_account_keys::table,
    objects::table,
    Eq<objects::object_id, smart_account_keys::account_id>,
>;

type Query<ST, GB> = data::Query<ST, Source, GB>;

/// Query the database for a `page` of the `SmartAccount`s selected by
/// `filter`, ordered by their id.
///
/// The page shows the live state: the keys and the accounts as the indexer
/// last wrote them. The nested fields of the accounts are read as of
/// `checkpoint_viewed_at`, the latest checkpoint indexed when the request is
/// served. Pages are not a snapshot, every page serves the current live
/// data.
pub(crate) async fn paginate(
    ctx: &Context<'_>,
    mut page: Page<Cursor>,
    filter: SmartAccountFilter,
    checkpoint_viewed_at: u64,
) -> Result<Connection<String, MoveObject>, Error> {
    let key_id = filter.key_id.as_slice().to_vec();

    page.set_live_view(checkpoint_viewed_at);
    let db: &Db = ctx.data_unchecked();
    let (prev, next, rows) = db
        .execute_repeatable(move |conn| {
            let (prev, next, rows) = page.paginate_query::<KeyWithAccount, _, _, _>(
                conn,
                checkpoint_viewed_at,
                move || {
                    smart_account_keys::table
                        .inner_join(
                            objects::table
                                .on(objects::object_id.eq(smart_account_keys::account_id)),
                        )
                        .filter(smart_account_keys::key_id.eq(key_id.clone()))
                        .select((smart_account_keys::all_columns, StoredObject::as_select()))
                        .into_boxed()
                },
            )?;
            Ok::<_, diesel::result::Error>((prev, next, rows.collect::<Vec<_>>()))
        })
        .await?;

    let mut connection = Connection::new(prev, next);
    for (key, stored_account) in rows {
        let cursor = account_cursor(&key).encode_cursor();
        let object = Object::try_from_stored_object(stored_account, checkpoint_viewed_at, None)?;
        let account = MoveObject::try_from(&object)
            .map_err(|_| Error::Internal(format!("{} is not a Move object", object.address)))?;
        connection.edges.push(Edge::new(cursor, account));
    }
    Ok(connection)
}

/// The cursor of the account the key row `key` belongs to.
fn account_cursor(key: &StoredSmartAccountKey) -> Cursor {
    Cursor::new(SmartAccountCursor {
        account_id: key.account_id.clone(),
    })
}

impl Checkpointed for Cursor {
    /// The cursor carries no checkpoint, the page is always a live view.
    fn checkpoint_viewed_at(&self) -> u64 {
        UNAVAILABLE_CHECKPOINT_SEQUENCE_NUMBER
    }
}

impl LiveCursor for Cursor {
    /// Nothing to set, the cursor carries no checkpoint.
    fn set_checkpoint_viewed_at(&mut self, _checkpoint_viewed_at: u64) {}
}

impl Target<Cursor> for KeyWithAccount {
    fn cursor(&self, _checkpoint_viewed_at: u64) -> Cursor {
        let (key, _account) = self;
        account_cursor(key)
    }
}

impl Paginated<Cursor> for KeyWithAccount {
    type Source = Source;

    fn filter_ge<ST, GB>(cursor: &Cursor, query: Query<ST, GB>) -> Query<ST, GB> {
        query.filter(smart_account_keys::account_id.ge(cursor.account_id.clone()))
    }

    fn filter_le<ST, GB>(cursor: &Cursor, query: Query<ST, GB>) -> Query<ST, GB> {
        query.filter(smart_account_keys::account_id.le(cursor.account_id.clone()))
    }

    fn order<ST, GB>(asc: bool, query: Query<ST, GB>) -> Query<ST, GB> {
        if asc {
            query.order_by(smart_account_keys::account_id.asc())
        } else {
            query.order_by(smart_account_keys::account_id.desc())
        }
    }
}
