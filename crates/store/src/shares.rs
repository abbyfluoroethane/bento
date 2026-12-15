use bento_types::{Access, InstanceId, Share, UserId};
use rusqlite::{OptionalExtension, params};

use crate::{Error, Result, Store, format_time, parse_time};

impl Store {
    /// Grants `user_id` a level of access to an instance, or changes the
    /// level of a share that exists. Shares key on UUID, never name
    /// (SPEC 10.2, 13.6, 16.1).
    pub async fn add_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
        level: Access,
    ) -> Result<()> {
        let clock = self.clock.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO shares (instance_uuid, user_id, created_at, level) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(instance_uuid, user_id) DO UPDATE SET level = excluded.level",
                params![instance_uuid, user_id, format_time(clock.now())?, level],
            )?;
            Ok(())
        })
        .await
    }

    /// Revokes a share. Removing a share that does not exist returns
    /// [`Error::NotFound`].
    pub async fn remove_share(&self, instance_uuid: InstanceId, user_id: UserId) -> Result<()> {
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "DELETE FROM shares WHERE instance_uuid = ? AND user_id = ?",
                params![instance_uuid, user_id],
            )?;
            if changed == 0 {
                return Err(Error::NotFound);
            }
            Ok(())
        })
        .await
    }

    /// Lists the shares of one instance.
    pub async fn shares_for(&self, instance_uuid: InstanceId) -> Result<Vec<Share>> {
        self.with_conn(move |conn| {
            let mut statement = conn.prepare(
                "SELECT instance_uuid, user_id, created_at, level FROM shares \
                 WHERE instance_uuid = ? ORDER BY user_id",
            )?;
            let rows = statement.query_map([instance_uuid], scan_share)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }

    /// Shares an instance with every account at `level`, or with `None`
    /// ends that share (SPEC 13.6). Ending a share that does not exist is
    /// not an error: the result is the state that was asked for.
    pub async fn set_everyone_share(
        &self,
        instance_uuid: InstanceId,
        level: Option<Access>,
    ) -> Result<()> {
        let clock = self.clock.clone();
        self.with_conn(move |conn| {
            match level {
                Some(level) => conn.execute(
                    "INSERT INTO everyone_shares (instance_uuid, level, created_at) VALUES (?, ?, ?) \
                     ON CONFLICT(instance_uuid) DO UPDATE SET level = excluded.level",
                    params![instance_uuid, level, format_time(clock.now())?],
                )?,
                None => conn.execute(
                    "DELETE FROM everyone_shares WHERE instance_uuid = ?",
                    params![instance_uuid],
                )?,
            };
            Ok(())
        })
        .await
    }

    /// The level every account has on an instance, if it is shared with
    /// everyone.
    pub async fn everyone_share(&self, instance_uuid: InstanceId) -> Result<Option<Access>> {
        self.with_conn(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT level FROM everyone_shares WHERE instance_uuid = ?",
                    params![instance_uuid],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await
    }

    /// Lists the instances a user can see without owning them: those shared
    /// with the user or with everyone at `connect` or above, oldest first.
    /// A `visit` share opens the website only, so it lists nothing
    /// (SPEC 13.6).
    pub async fn instances_shared_with(
        &self,
        user_id: UserId,
    ) -> Result<Vec<bento_types::Instance>> {
        self.list_instances(
            "WHERE owner_id != ?1 AND ( \
                 uuid IN (SELECT instance_uuid FROM shares \
                          WHERE user_id = ?1 AND level IN ('connect', 'manage')) \
                 OR uuid IN (SELECT instance_uuid FROM everyone_shares \
                             WHERE level IN ('connect', 'manage'))) \
             ORDER BY created_at, uuid",
            vec![rusqlite::types::Value::Integer(user_id.0)],
        )
        .await
    }

    /// The level shares give `user_id` on an instance: the higher of the
    /// user's own share and the share with everyone. `None` means no share.
    /// It does not look at ownership; an owner needs no share.
    pub async fn access_for(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<Option<Access>> {
        self.with_conn(move |conn| {
            let mut statement = conn.prepare(
                "SELECT level FROM shares WHERE instance_uuid = ?1 AND user_id = ?2 \
                 UNION ALL SELECT level FROM everyone_shares WHERE instance_uuid = ?1",
            )?;
            let levels = statement
                .query_map(params![instance_uuid, user_id], |row| {
                    row.get::<_, Access>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(levels.into_iter().max())
        })
        .await
    }

    /// Reports whether `user_id` owns the instance or holds at least
    /// `level` on it. Every authorization check comes through here
    /// (SPEC 13.6).
    pub async fn has_level(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
        level: Access,
    ) -> Result<bool> {
        let owner = self
            .with_conn(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM instances WHERE uuid = ? AND owner_id = ?",
                        params![instance_uuid, user_id],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })
            .await?;
        if owner {
            return Ok(true);
        }
        Ok(self
            .access_for(instance_uuid, user_id)
            .await?
            .is_some_and(|held| held >= level))
    }

    /// Reports whether `user_id` may open a shell on the instance and see
    /// it in the dashboard: the owner, or `connect` and above. The SSH
    /// frontend and the command line run this check on every request
    /// (SPEC 12, 13.1).
    pub async fn has_access(&self, instance_uuid: InstanceId, user_id: UserId) -> Result<bool> {
        self.has_level(instance_uuid, user_id, Access::Connect)
            .await
    }

    /// Reports whether `user_id` may open the instance's website: the
    /// owner, or any share (SPEC 11.4).
    pub async fn may_visit(&self, instance_uuid: InstanceId, user_id: UserId) -> Result<bool> {
        self.has_level(instance_uuid, user_id, Access::Visit).await
    }
}

fn scan_share(row: &rusqlite::Row<'_>) -> rusqlite::Result<Share> {
    let created: String = row.get(2)?;
    Ok(Share {
        instance_uuid: row.get(0)?,
        user_id: row.get(1)?,
        level: row.get(3)?,
        created_at: parse_time(2, &created)?,
    })
}

#[cfg(test)]
mod tests {
    use bento_types::{Access, Capacity};
    use std::time::Duration;

    use crate::Error;
    use crate::tests::{new_test_store, seed_store, test_instance, test_range};

    #[tokio::test]
    async fn shares_and_access() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let friend = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        let stranger = store
            .register_user("carol", "carol@example.org", None, test_range())
            .await
            .unwrap();
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        store
            .add_share(instance.uuid, friend.id, Access::Connect)
            .await
            .unwrap();
        store
            .add_share(instance.uuid, friend.id, Access::Connect)
            .await
            .unwrap();
        for (label, user_id, expected) in [
            ("owner", owner.id, true),
            ("shared user", friend.id, true),
            ("stranger", stranger.id, false),
        ] {
            assert_eq!(
                store.has_access(instance.uuid, user_id).await.unwrap(),
                expected,
                "{label}"
            );
        }
        let shared = store.instances_shared_with(friend.id).await.unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].uuid, instance.uuid);
        store.remove_share(instance.uuid, friend.id).await.unwrap();
        assert!(matches!(
            store.remove_share(instance.uuid, friend.id).await,
            Err(Error::NotFound)
        ));
    }

    /// Each level opens what it names and nothing above it, for a share
    /// with one user and for the share with everyone alike (SPEC 13.6).
    #[tokio::test]
    async fn each_level_grants_itself_and_the_levels_below() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let friend = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        let stranger = store
            .register_user("carol", "carol@example.org", None, test_range())
            .await
            .unwrap();
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        let uuid = instance.uuid;

        // (the friend's share, the share with everyone) and what follows:
        // may visit, may connect, the level held, and whether it is listed.
        let cases = [
            (None, None, false, false, None, false),
            (
                Some(Access::Visit),
                None,
                true,
                false,
                Some(Access::Visit),
                false,
            ),
            (
                Some(Access::Connect),
                None,
                true,
                true,
                Some(Access::Connect),
                true,
            ),
            (
                Some(Access::Manage),
                None,
                true,
                true,
                Some(Access::Manage),
                true,
            ),
            (
                None,
                Some(Access::Visit),
                true,
                false,
                Some(Access::Visit),
                false,
            ),
            (
                None,
                Some(Access::Connect),
                true,
                true,
                Some(Access::Connect),
                true,
            ),
            // The higher of the two wins, whichever side holds it.
            (
                Some(Access::Visit),
                Some(Access::Manage),
                true,
                true,
                Some(Access::Manage),
                true,
            ),
            (
                Some(Access::Manage),
                Some(Access::Visit),
                true,
                true,
                Some(Access::Manage),
                true,
            ),
        ];
        for (own, everyone, visit, connect, held, listed) in cases {
            match own {
                Some(level) => store.add_share(uuid, friend.id, level).await.unwrap(),
                None => {
                    let _ = store.remove_share(uuid, friend.id).await;
                }
            }
            store.set_everyone_share(uuid, everyone).await.unwrap();
            let case = format!("share {own:?}, everyone {everyone:?}");
            assert_eq!(
                store.may_visit(uuid, friend.id).await.unwrap(),
                visit,
                "{case}"
            );
            assert_eq!(
                store.has_access(uuid, friend.id).await.unwrap(),
                connect,
                "{case}"
            );
            assert_eq!(
                store.access_for(uuid, friend.id).await.unwrap(),
                held,
                "{case}"
            );
            let seen = store.instances_shared_with(friend.id).await.unwrap();
            assert_eq!(seen.len() == 1, listed, "{case}");
            assert_eq!(
                store.everyone_share(uuid).await.unwrap(),
                everyone,
                "{case}"
            );
        }

        // The owner needs no share, and is never listed as shared with.
        store
            .set_everyone_share(uuid, Some(Access::Manage))
            .await
            .unwrap();
        assert!(
            store
                .has_level(uuid, owner.id, Access::Manage)
                .await
                .unwrap()
        );
        assert_eq!(
            store.access_for(uuid, owner.id).await.unwrap(),
            Some(Access::Manage)
        );
        assert!(
            store
                .instances_shared_with(owner.id)
                .await
                .unwrap()
                .is_empty()
        );
        // A stranger gets exactly what everyone gets.
        assert!(
            store
                .has_level(uuid, stranger.id, Access::Manage)
                .await
                .unwrap()
        );
        store.set_everyone_share(uuid, None).await.unwrap();
        store.set_everyone_share(uuid, None).await.unwrap();
        assert!(!store.may_visit(uuid, stranger.id).await.unwrap());

        // Changing a share's level keeps one row.
        store
            .add_share(uuid, friend.id, Access::Visit)
            .await
            .unwrap();
        store
            .add_share(uuid, friend.id, Access::Manage)
            .await
            .unwrap();
        let shares = store.shares_for(uuid).await.unwrap();
        assert_eq!(shares.len(), 1);
        assert_eq!(shares[0].level, Access::Manage);
    }
}
