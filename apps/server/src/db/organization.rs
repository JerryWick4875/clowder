use rusqlite::{Connection, OptionalExtension, ToSql, TransactionBehavior, params};

use super::{Store, StoreError};

#[derive(Debug, PartialEq, Eq)]
pub struct SessionOrganization {
    pub title: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    pub revision: i64,
}

pub enum OrganizationChange<'a> {
    Title(Option<&'a str>),
    Pinned(bool),
    Archived(bool),
}

#[derive(Debug, PartialEq, Eq)]
pub enum OrganizationWrite {
    NotFound,
    Conflict,
    Updated(i64),
}

fn read_root(
    conn: &Connection,
    account_id: i64,
    session_id: &str,
) -> Result<Option<SessionOrganization>, StoreError> {
    // Every confirmed child retains its unique reserved ID, including after completion.
    Ok(conn.query_row(
        "SELECT o.title, coalesce(o.pinned, 0), coalesce(o.archived, 0), coalesce(o.revision, 0)
         FROM chat_sessions s LEFT JOIN session_organization o ON o.session_id = s.id
         WHERE s.account_id = ?1 AND s.id = ?2 AND NOT EXISTS (
            SELECT 1 FROM delegations WHERE reserved_child_session_id = s.id
         )",
        params![account_id, session_id],
        |row| Ok(SessionOrganization {
            title: row.get(0)?,
            pinned: row.get(1)?,
            archived: row.get(2)?,
            revision: row.get(3)?,
        }),
    ).optional()?)
}

impl Store {
    pub fn session_organization(
        &self,
        account_id: i64,
        session_id: &str,
    ) -> Result<Option<SessionOrganization>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        read_root(&conn, account_id, session_id)
    }

    pub fn update_session_organization(
        &self,
        account_id: i64,
        session_id: &str,
        expected_revision: i64,
        change: OrganizationChange<'_>,
    ) -> Result<OrganizationWrite, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        // Serialize the absent-row case across connections before testing revision zero.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(current) = read_root(&tx, account_id, session_id)? else {
            return Ok(OrganizationWrite::NotFound);
        };
        if current.revision != expected_revision {
            return Ok(OrganizationWrite::Conflict);
        }
        let (field, value): (_, &dyn ToSql) = match &change {
            OrganizationChange::Title(value) => ("title", value),
            OrganizationChange::Pinned(value) => ("pinned", value),
            OrganizationChange::Archived(value) => ("archived", value),
        };
        let revision = tx.query_row(
            &format!(
                "INSERT INTO session_organization (session_id, {field}, revision) VALUES (?1, ?2, 1)
                 ON CONFLICT(session_id) DO UPDATE SET {field} = excluded.{field}, revision = revision + 1
                 RETURNING revision"
            ),
            params![session_id, value],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(OrganizationWrite::Updated(revision))
    }
}
