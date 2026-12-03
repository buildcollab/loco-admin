use sea_orm_migration::{prelude::*, sea_orm::DbBackend};

/// loco 1.x creates primary keys as `BIGINT` (`ColType::PkAuto`); databases
/// created under the 0.16-era fork have `users.id` as `INT4`, which the `i64`
/// entity cannot decode. Widening is a no-op on a table that is already
/// `BIGINT`, so this is safe on fresh and existing databases alike.
#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, m: &SchemaManager) -> Result<(), DbErr> {
        if m.get_database_backend() == DbBackend::Postgres {
            m.get_connection()
                .execute_unprepared("ALTER TABLE users ALTER COLUMN id TYPE BIGINT")
                .await?;
        }
        Ok(())
    }

    async fn down(&self, _m: &SchemaManager) -> Result<(), DbErr> {
        // Narrowing could lose ids; the wider type is always compatible.
        Ok(())
    }
}
