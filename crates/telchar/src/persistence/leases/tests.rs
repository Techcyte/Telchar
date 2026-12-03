use super::*;
use telchar_test_support::postgres::PostgresFixture;

#[test]
fn abandoned_candidates_avoid_repeated_historical_lease_scans() {
    let fixture = PostgresFixture::start();
    migrate(fixture.url()).unwrap();
    let mut client = fixture.connect();
    client.batch_execute(
        "INSERT INTO protocol_sessions (session_id, requester_reference, state, closed_at)
         SELECT 'session-' || n, repeat('a', 64), 'closed', now()
         FROM generate_series(1, 20000) n;
         INSERT INTO build_requests (request_id, derivation_path, system)
         SELECT 'request-' || lpad(n::text, 6, '0'),
             '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-history.drv', 'x86_64-linux'
         FROM generate_series(1, 20000) n;
         INSERT INTO request_attachments (session_id, request_id, state, detached_at)
         SELECT 'session-' || n, 'request-' || lpad(n::text, 6, '0'), 'detached', now()
         FROM generate_series(1, 20000) n;
         INSERT INTO store_leases (lease_id, owner_kind, owner_id, store_path, purpose,
             state, nar_size, created_at, released_at, reconciled_at)
         SELECT request_id || '-' || n, 'request', request_id,
             '/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-input', 'input', 'reconciled', 1,
             now() - interval '60 days', now() - interval '50 days', now() - interval '40 days'
         FROM build_requests CROSS JOIN generate_series(1, 50) n;
         INSERT INTO store_leases (lease_id, owner_kind, owner_id, store_path, purpose, state, nar_size)
         SELECT request_id || '-active-' || n, 'request', request_id,
             '/nix/store/cccccccccccccccccccccccccccccccc-active', 'input', 'active', 1
         FROM build_requests CROSS JOIN generate_series(1, 50) n
         WHERE request_id > 'request-019600';
         ANALYZE;
         SET work_mem = '64kB';",
    ).unwrap();

    // Keep the active set too large for a hashed EXISTS subplan at this memory
    // budget. Correlated owner probes must not revisit every historical input.
    let explain = format!(
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {}",
        ABANDONED_REQUEST_LEASE_CANDIDATES_SQL.replace("$1", "256")
    );
    let messages = client.simple_query(&explain).unwrap();
    let json = messages
        .iter()
        .find_map(|message| match message {
            postgres::SimpleQueryMessage::Row(row) => row.get(0),
            _ => None,
        })
        .unwrap();
    let plan: serde_json::Value = serde_json::from_str(json).unwrap();
    let root = &plan[0]["Plan"];
    let buffers =
        root["Shared Hit Blocks"].as_u64().unwrap() + root["Shared Read Blocks"].as_u64().unwrap();
    println!(
        "abandoned candidates: buffers={buffers}, execution_ms={}",
        plan[0]["Execution Time"]
    );
    assert_eq!(root["Actual Rows"].as_u64(), Some(256));
    assert!(
        buffers < 100_000,
        "historical lease probe amplification: {buffers} buffers"
    );

    let candidates = client
        .query(ABANDONED_REQUEST_LEASE_CANDIDATES_SQL, &[&256_i64])
        .unwrap();
    assert_eq!(candidates.len(), 256);
    for (offset, row) in candidates.iter().enumerate() {
        assert_eq!(
            row.get::<_, String>(1),
            format!("request-{:06}", 19601 + offset)
        );
        assert_eq!(row.get::<_, String>(2), "detached");
    }
}
