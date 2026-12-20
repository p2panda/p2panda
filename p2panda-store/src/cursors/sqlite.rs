// SPDX-License-Identifier: MIT OR Apache-2.0

use p2panda_core::cbor::{decode_cbor, encode_cbor};
use p2panda_core::traits::Author;
use p2panda_core::{Cursor, LogId};
use serde::{Deserialize, Serialize};
use sqlx::{query, query_scalar};

use crate::cursors::CursorStore;
use crate::{SqliteError, SqliteStore};

impl<A, L> CursorStore<A, L> for SqliteStore
where
    A: Author + Serialize + for<'de> Deserialize<'de>,
    L: LogId,
{
    type Error = SqliteError;

    /// Returns the cursor matching the given name from the database.
    async fn get_cursor_tx(
        &self,
        name: impl AsRef<str>,
    ) -> Result<Option<Cursor<A, L>>, Self::Error> {
        let state_bytes: Option<Vec<u8>> = self
            .tx(async |tx| {
                query_scalar(
                    "
                    SELECT
                        cursor
                    FROM
                        cursors_v1
                    WHERE
                        name = ?
                    ",
                )
                .bind(name.as_ref())
                .fetch_optional(&mut **tx)
                .await
                .map_err(SqliteError::Sqlite)
            })
            .await?;

        if let Some(bytes) = state_bytes {
            let cursor: Cursor<A, L> = decode_cbor(&bytes[..])
                .map_err(|err| SqliteError::Decode("cursor".into(), err.into()))?;
            Ok(Some(cursor))
        } else {
            Ok(None)
        }
    }

    /// Inserts the given cursor into the database.
    async fn set_cursor_tx(&self, cursor: &Cursor<A, L>) -> Result<(), Self::Error> {
        self.tx(async |tx| {
            query(
                "
                INSERT
                    INTO
                        cursors_v1(name, cursor)
                    VALUES
                        (?, ?)
                ON CONFLICT(name)
                DO UPDATE
                    SET
                        cursor = EXCLUDED.cursor
                ",
            )
            .bind(cursor.name())
            .bind(
                encode_cbor(&cursor)
                    .map_err(|err| SqliteError::Encode("cursor".to_string(), err))?,
            )
            .execute(&mut **tx)
            .await
            .map_err(SqliteError::Sqlite)
        })
        .await?;

        Ok(())
    }

    /// Deletes the cursor matching the given name from the database.
    async fn delete_cursor_tx(&self, name: impl AsRef<str>) -> Result<(), Self::Error> {
        self.tx(async |tx| {
            query(
                "
                DELETE FROM
                    cursors_v1
                WHERE
                    name = ?
                ",
            )
            .bind(name.as_ref())
            .execute(&mut **tx)
            .await
            .map_err(SqliteError::Sqlite)
        })
        .await?;

        Ok(())
    }
}
