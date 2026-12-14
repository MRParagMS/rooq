//! Compile checks for the Rust snippets in `docs/security.md`, plus checks of
//! the SQL the guide shows. Database-backed snippets are compiled, not run.

#![allow(dead_code)]

use rooq::prelude::*;

// ---- PII and Debug redaction --------------------------------------------------

mod pii {
    use rooq::prelude::*;

    #[derive(Entity, Clone)]
    #[rooq(table = "customers", debug)]
    pub struct Customer {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub display_name: String,
        #[rooq(pii, unique)]
        pub email: String,
        #[rooq(pii(erase = "null"))]
        pub phone: Option<String>,
        #[rooq(pii(erase = "hash"))]
        pub legal_name: String,
    }

    rooq::schema! {
        pub struct PiiSchema;
        pg_version = 18;
        entities = [Customer];
    }
}

// ---- Column encryption, per-subject keys, erasure --------------------------------

mod enc {
    use rooq::prelude::*;

    #[derive(Entity, Clone)]
    #[rooq(table = "users", debug)]
    pub struct User {
        #[rooq(primary_key)]
        pub id: Uuid,
        pub name: String,
        #[rooq(encrypted(key = "pii", searchable), unique)]
        pub email: String,
        #[rooq(encrypted(key = "pii"))]
        pub national_id: Option<String>,
        #[rooq(encrypted(key = per_subject(User::id)))]
        pub diary: Option<String>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders")]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(references = User, erase = "delete")]
        pub user_id: Uuid,
        #[rooq(encrypted(key = per_subject(User::id)))]
        pub shipping_address: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "reviews")]
    pub struct Review {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(references = User, erase = "anonymize", on_delete = "set null")]
        pub user_id: Option<Uuid>,
        #[rooq(pii(erase = "hash"))]
        pub author_name: String,
        pub body: String,
    }

    rooq::schema! {
        pub struct EncSchema;
        pg_version = 18;
        entities = [User, Order, Review];
    }
}

// ---- Normalized blind indexes and keys stored in the database ----------------------

mod keys {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "patients", erase = "delete")]
    pub struct Patient {
        #[rooq(primary_key)]
        pub id: i64,
        #[rooq(encrypted(key = "pii", searchable(normalize = "trim,lowercase")), unique)]
        pub email: String,
        #[rooq(encrypted(key = "pii", searchable(normalize = "digits")))]
        pub phone: String,
        #[rooq(encrypted(key = per_subject(Patient::id)))]
        pub notes: String,
    }

    rooq::schema! {
        pub struct KeysSchema;
        pg_version = 18;
        subject_keys = true;
        entities = [Patient];
    }
}

// ---- Row-level security and policies ----------------------------------------------

mod rls {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "documents")]
    #[rooq(
        rls(force),
        policy(
            name = "documents_owner",
            using = "owner = current_setting('app.user_id', true)",
            with_check = "owner = current_setting('app.user_id', true)"
        ),
        policy(
            name = "documents_public_read",
            for_ = "select",
            to("app_readonly"),
            using = "is_public"
        )
    )]
    pub struct Document {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub owner: String,
        pub is_public: bool,
        pub body: String,
    }

    rooq::schema! {
        pub struct RlsSchema;
        pg_version = 18;
        entities = [Document];
    }
}

// ---- Roles and grants -------------------------------------------------------------

mod roles {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "accounts")]
    pub struct Account {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub name: String,
        #[rooq(grant(select("app_support")))]
        pub plan: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "api_tokens", grants(readonly = "none"))]
    pub struct ApiToken {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub account_id: i64,
        pub token_hash: Vec<u8>,
    }

    rooq::schema! {
        pub struct RolesSchema;
        pg_version = 18;
        roles { owner = "app_owner", runtime = "app_runtime", readonly = "app_readonly" }
        entities = [Account, ApiToken];
    }
}

// ---- Shared-table tenancy -------------------------------------------------------

mod tenancy {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "stores", global)]
    pub struct Store {
        #[rooq(primary_key)]
        pub id: i64,
        pub name: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "projects", tenant_scoped)]
    pub struct Project {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(tenant)]
        pub tenant_id: i64,
        pub name: String,
    }

    rooq::schema! {
        pub struct TenantSchema;
        pg_version = 18;
        tenancy = shared(column = "tenant_id", ty = i64, setting = "app.tenant_id");
        entities = [Store, Project];
    }
}

// ---- Snippets ---------------------------------------------------------------------

/// Installing a key provider.
fn snippet_1() {
    // Production: keys from ROOQ_KEY_<NAME>_<ID> environment variables.
    rooq::crypto::set_key_provider(rooq::crypto::EnvKeys);
}

/// Keys held in memory, for tests.
fn snippet_2() {
    let k1 = rooq::crypto::StaticKeys::generate();
    rooq::crypto::set_key_provider(rooq::crypto::StaticKeys::new().with_key("pii", 1, k1));
}

/// Rotation with an in-memory provider: key 2 encrypts, key 1 still decrypts.
fn snippet_3(k1: [u8; 32], k2: [u8; 32]) {
    rooq::crypto::set_key_provider(
        rooq::crypto::StaticKeys::new()
            .with_key("pii", 1, k1)
            .with_key("pii", 2, k2),
    );
}

/// Writing and querying encrypted fields.
async fn snippet_4(ctx: DslContext) -> rooq::Result<()> {
    use enc::*;
    let ada = ctx
        .insert_new(NewUser {
            id: Uuid::now_v7(),
            name: "Ada".into(),
            email: "ada@example.com".into(),
            national_id: Some("010190-12345".into()),
            diary: None,
        })
        .await?;
    let found: Vec<User> = ctx
        .select_from(USER)
        .where_(USER.email.eq("ada@example.com".to_string()))
        .fetch_into()
        .await?;
    assert_eq!(found[0].id, ada.id);
    Ok(())
}

/// Re-encrypting existing values after a rotation.
async fn snippet_5(ctx: DslContext) -> rooq::Result<()> {
    use enc::*;
    let n = ctx.rotate_keys(USER, "email", 500).await?;
    println!("{n} values re-encrypted");
    Ok(())
}

/// Per-subject keys stored in `rooq_subject_keys`, wrapped by a master key.
fn snippet_6(database_url: &str) -> Result<(), rooq::BoxError> {
    let master = rooq::crypto::EnvKeys;
    let provider = rooq::crypto::TableKeys::connect(database_url, master, "master")?
        .with_cache_ttl(std::time::Duration::from_secs(10));
    rooq::crypto::set_key_provider(provider);
    Ok(())
}

/// The right to erasure.
async fn snippet_7(ctx: DslContext, user_id: Uuid) -> rooq::Result<()> {
    use enc::*;
    let report = ctx.erase_subject(USER, user_id).await?;
    for t in &report.tables {
        println!("{}: {} deleted, {} anonymized", t.table, t.deleted, t.anonymized);
    }
    println!("{} subject key(s) shredded", report.shredded_keys);
    Ok(())
}

/// A redacted constraint violation.
async fn snippet_8(ctx: DslContext) -> rooq::Result<()> {
    use pii::*;
    let result = ctx
        .insert_new(NewCustomer {
            display_name: "Eve".into(),
            email: "ada@example.com".into(),
            phone: None,
            legal_name: "Eve Example".into(),
        })
        .await;
    match result {
        Err(e) if e.is_unique_violation("customers_email_key") => {
            // e.to_string() shows `Key (email)=([redacted]) already exists.`
            eprintln!("{e}");
        }
        other => {
            other?;
        }
    }
    Ok(())
}

/// Checking the runtime role at startup.
async fn snippet_9(ctx: DslContext) -> rooq::Result<()> {
    // Errors if the role is a superuser, has BYPASSRLS, owns tables or can CREATE.
    ctx.verify_runtime_role().await?;
    for finding in ctx.check_runtime_role().await? {
        eprintln!("{finding}");
    }
    Ok(())
}

/// Comparing the runtime role's privileges with the declared grants.
async fn snippet_10(ctx: DslContext) -> rooq::Result<()> {
    use roles::RolesSchema;
    let model = <RolesSchema as SchemaDef>::model();
    if let Some(role) = <RolesSchema as SchemaDef>::RUNTIME_ROLE {
        for finding in rooq::schema::check_role_privileges(&ctx, &model, role).await? {
            eprintln!("{finding}");
        }
    }
    Ok(())
}

/// Tenant-scoped contexts.
async fn snippet_11(ctx: DslContext) -> rooq::Result<()> {
    use tenancy::*;
    let ctx = ctx.with_tenant_setting(<TenantSchema as SchemaDef>::TENANT_SETTING);
    let t1 = ctx.for_tenant(1);
    let p = t1
        .insert_new(NewProject { tenant_id: Defaultable::Default, name: "apollo".into() })
        .await?;
    assert_eq!(p.tenant_id, 1);
    let mine: Vec<Project> = t1.select_from(PROJECT).fetch_into().await?;
    assert!(mine.iter().all(|p| p.tenant_id == 1));
    Ok(())
}

/// Per-request settings for policies.
async fn snippet_13(ctx: DslContext, user_id: i64) -> rooq::Result<()> {
    use rls::*;
    let as_user = ctx.with_setting("app.user_id", user_id.to_string());
    let _docs: Vec<Document> = as_user.select_from(DOCUMENT).fetch_into().await?;
    Ok(())
}

/// Cross-tenant work on a separate pool, recorded as the platform admin.
async fn snippet_12(ctx: DslContext, admin_url: &str) -> rooq::Result<()> {
    use tenancy::*;
    let admin_ctx = DslContext::connect(admin_url)?; // a role with BYPASSRLS
    let admin = ctx.as_platform_admin(admin_ctx.pool().unwrap().clone(), "ops");
    let all: Vec<Project> = admin.select_from(PROJECT).fetch_into().await?;
    println!("{} projects across all tenants", all.len());
    Ok(())
}

// ---- Checks of the SQL shown in the guide ----------------------------------------

fn ddl<S: SchemaDef>() -> String {
    rooq::schema::ddl::render_schema(&S::model(), true)
}

fn contains_all(text: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !text.contains(**n)).collect();
    assert!(missing.is_empty(), "missing {missing:#?} in\n{text}");
}

#[test]
fn print_ddl() {
    if std::env::var("GUIDE_SHOW").is_ok() {
        for d in [
            ddl::<pii::PiiSchema>(),
            ddl::<enc::EncSchema>(),
            ddl::<keys::KeysSchema>(),
            ddl::<rls::RlsSchema>(),
            ddl::<roles::RolesSchema>(),
            ddl::<tenancy::TenantSchema>(),
        ] {
            println!("{d}\n----------------");
        }
    }
}

#[test]
fn debug_is_redacted() {
    let c = pii::Customer {
        id: 1,
        display_name: "Ada".into(),
        email: "ada@example.com".into(),
        phone: Some("+47 555".into()),
        legal_name: "Ada Lovelace".into(),
    };
    let shown = format!("{c:?}");
    assert_eq!(
        shown,
        r#"Customer { id: 1, display_name: "Ada", email: "[redacted]", phone: "[redacted]", legal_name: "[redacted]", .. }"#
    );
    assert!(shown.contains("[redacted]") && !shown.contains("ada@"), "{shown}");
    assert!(shown.contains("Ada"), "{shown}");
}

#[test]
fn normalization() {
    assert_eq!(rooq::crypto::normalize("trim,lowercase", b"  Ada@Example.COM "), b"ada@example.com");
    assert_eq!(rooq::crypto::normalize("digits", b"+1 (555) 010-9999"), b"15550109999");
}

#[test]
fn rendered_queries() {
    rooq::crypto::set_key_provider(
        rooq::crypto::StaticKeys::new().with_key("pii", 1, rooq::crypto::StaticKeys::generate()),
    );
    let ctx = DslContext::connect("postgres://app@localhost/app").unwrap();
    let (sql, _) = ctx
        .select_from(enc::USER)
        .where_(enc::USER.email.eq("ada@example.com".to_string()))
        .render();
    if std::env::var("GUIDE_SHOW").is_ok() {
        println!("{sql}");
    }
    assert!(sql.contains("email_bidx = $1"), "{sql}");
    let t1 = ctx.for_tenant(1);
    let (sql, _) = t1.select_from(tenancy::PROJECT).render();
    if std::env::var("GUIDE_SHOW").is_ok() {
        println!("{sql}");
    }
    assert!(sql.contains("tenant_id = current_setting('app.tenant_id')::bigint"), "{sql}");
}

#[test]
fn rendered_ddl() {
    contains_all(
        &ddl::<enc::EncSchema>(),
        &["email       bytea NOT NULL", "email_bidx  bytea NOT NULL", "CONSTRAINT users_email_bidx_key UNIQUE (email_bidx)"],
    );
    contains_all(&ddl::<pii::PiiSchema>(), &["COMMENT ON COLUMN public.customers.email IS 'rooq:pii';"]);
    contains_all(
        &ddl::<rls::RlsSchema>(),
        &[
            "ALTER TABLE public.documents FORCE ROW LEVEL SECURITY;",
            "CREATE POLICY documents_public_read ON public.documents AS PERMISSIVE FOR SELECT TO app_readonly USING (is_public);",
        ],
    );
    let roles = ddl::<roles::RolesSchema>();
    contains_all(
        &roles,
        &[
            "GRANT SELECT (plan) ON public.accounts TO app_support;",
            "GRANT USAGE ON SCHEMA public TO app_runtime;",
            "ALTER DEFAULT PRIVILEGES FOR ROLE app_owner IN SCHEMA public GRANT SELECT ON TABLES TO app_runtime;",
        ],
    );
    assert!(!roles.contains("ON public.api_tokens TO app_readonly"));
    contains_all(
        &ddl::<tenancy::TenantSchema>(),
        &["CREATE POLICY tenant_isolation ON public.projects", "CONSTRAINT projects_tenant_id_id_key UNIQUE (tenant_id, id)"],
    );
    contains_all(&ddl::<keys::KeysSchema>(), &["CREATE TABLE public.rooq_subject_keys ("]);
}
