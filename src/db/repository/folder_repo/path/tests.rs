use aster_forge_validation::name_key::FoldedName;
use sea_orm::DbBackend;

use super::build_resolve_path_chain_query;

#[test]
fn requested_segments_use_portable_explicit_column_names() {
    let segments = [
        FoldedName::new("projects"),
        FoldedName::new("docs"),
        FoldedName::new("Résumé.txt"),
    ];
    for backend in [DbBackend::Sqlite, DbBackend::Postgres, DbBackend::MySql] {
        let sql = backend
            .build(&build_resolve_path_chain_query(7, None, &segments).unwrap())
            .sql;
        assert!(
            sql.contains("requested_segments")
                && sql.contains("segment_index")
                && sql.contains("name_key"),
            "{backend:?}: {sql}"
        );
        assert!(!sql.contains("column1"), "{backend:?}: {sql}");
        assert!(!sql.contains("column_1"), "{backend:?}: {sql}");
        assert!(sql.contains("WITH RECURSIVE"), "{backend:?}: {sql}");
        assert!(sql.contains("name_key"), "{backend:?}: {sql}");
    }
    let mysql = DbBackend::MySql
        .build(&build_resolve_path_chain_query(7, None, &segments).unwrap())
        .sql;
    assert!(mysql.contains("VALUES ROW("), "{mysql}");
    assert!(
        mysql.contains("`requested_segments` (`segment_index`, `name_key`)"),
        "{mysql}"
    );
}
