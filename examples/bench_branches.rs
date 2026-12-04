//! Phase 4 benchmark: 1,000 branches of a 10 MB FerrousDB database
//! (each created, switched to, read, written, and deleted), plus restore point
//! measurements (Phase 3), for comparison against BranchBench.
//!
//! Run with: `cargo run --release --example bench_branches`

use std::{
    fs,
    time::{Duration, Instant},
};

use ferrous_db::{CheckpointMode, Database, Param};

fn main() {
    let dir = std::env::temp_dir().join(format!("ferrous_branch_bench_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ten_mb.ferrous");

    let db = Database::open(&db_path).unwrap();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, payload TEXT NOT NULL)")
        .unwrap();

    // Populate until the database file reaches ~10 MiB.
    let chunk = "x".repeat(900);
    conn.begin().unwrap();
    for i in 1..=7_300i64 {
        conn.execute_with(
            "INSERT INTO docs VALUES (?, ?)",
            [Param::from(i), Param::from(chunk.as_str())],
        )
        .unwrap();
    }
    conn.commit().unwrap();
    db.checkpoint(CheckpointMode::Truncate).unwrap();

    let db_bytes = fs::metadata(&db_path).unwrap().len();
    let db_mb = db_bytes as f64 / (1024.0 * 1024.0);
    println!("Seeded database: {:.2} MiB ({} bytes)", db_mb, db_bytes);

    // Measure restore point save & undo on the 10 MB database.
    let t_rp_save = Instant::now();
    let rp = conn.create_restore_point("bench_rp").unwrap();
    let rp_save_ms = t_rp_save.elapsed().as_secs_f64() * 1000.0;
    conn.execute("UPDATE docs SET payload = 'mutated' WHERE id = 1")
        .unwrap();
    let t_rp_undo = Instant::now();
    conn.restore_to("bench_rp").unwrap();
    let rp_undo_ms = t_rp_undo.elapsed().as_secs_f64() * 1000.0;
    conn.drop_restore_point("bench_rp").unwrap();
    println!(
        "Restore point (10 MiB, {} bytes): save={:.2} ms, undo={:.2} ms",
        rp.bytes, rp_save_ms, rp_undo_ms
    );

    // Measure 1,000 full branch cycles: create, switch, read, write, switch back, delete.
    const CYCLES: usize = 1_000;
    let mut create_total = Duration::ZERO;
    let mut switch_to_total = Duration::ZERO;
    let mut rw_total = Duration::ZERO;
    let mut switch_back_total = Duration::ZERO;
    let mut delete_total = Duration::ZERO;

    let wall_start = Instant::now();
    for i in 0..CYCLES {
        let name = format!("b{i}");

        let t0 = Instant::now();
        conn.branch_create(&name).unwrap();
        create_total += t0.elapsed();

        let t1 = Instant::now();
        conn.branch_switch(&name).unwrap();
        switch_to_total += t1.elapsed();

        let t2 = Instant::now();
        let _ = conn.query("SELECT id FROM docs WHERE id = 1").unwrap();
        conn.execute_with(
            "UPDATE docs SET payload = ? WHERE id = 1",
            [format!("branch-{i}")],
        )
        .unwrap();
        rw_total += t2.elapsed();

        let t3 = Instant::now();
        conn.branch_switch("main").unwrap();
        switch_back_total += t3.elapsed();

        let t4 = Instant::now();
        conn.branch_delete(&name).unwrap();
        delete_total += t4.elapsed();
    }
    let wall_total = wall_start.elapsed();

    let avg_ms = |d: Duration| d.as_secs_f64() * 1000.0 / (CYCLES as f64);
    println!("--- {} branch cycles on {:.2} MiB DB ---", CYCLES, db_mb);
    println!("Total wall time:       {:.2} s", wall_total.as_secs_f64());
    println!("Avg branch create:     {:.2} ms", avg_ms(create_total));
    println!("Avg branch switch to:  {:.2} ms", avg_ms(switch_to_total));
    println!("Avg read + write:      {:.2} ms", avg_ms(rw_total));
    println!("Avg branch switch back:{:.2} ms", avg_ms(switch_back_total));
    println!("Avg branch delete:     {:.2} ms", avg_ms(delete_total));

    // Also measure O(dirty pages) CoW overlay branching on the same 10 MiB base file.
    conn.checkpoint(CheckpointMode::Truncate).unwrap();
    let cow_start = Instant::now();
    let mut cow_dirty_pages = 0usize;
    let mut cow_delta_bytes = 0u64;
    for i in 0..CYCLES {
        let delta = dir.join(format!("cow_{i}.delta"));
        let (cow_db, overlay) =
            Database::open_cow_branch(&db_path, &delta, ferrous_db::OpenOptions::default())
                .unwrap();
        let mut cow_conn = cow_db.connect();
        let _ = cow_conn.query("SELECT id FROM docs WHERE id = 1").unwrap();
        cow_conn
            .execute_with(
                "UPDATE docs SET payload = ? WHERE id = 1",
                [format!("cow-{i}")],
            )
            .unwrap();
        cow_conn.checkpoint(CheckpointMode::Truncate).unwrap();
        cow_dirty_pages = overlay.dirty_page_count();
        cow_delta_bytes = overlay.delta_bytes().unwrap_or(0);
        drop(cow_conn);
        drop(cow_db);
        let _ = fs::remove_file(&delta);
        let _ = fs::remove_file(dir.join(format!("cow_{i}.delta.cow_{i}.cow.ferrous.wal")));
    }
    let cow_wall = cow_start.elapsed();
    println!(
        "--- {} CoW overlay cycles on {:.2} MiB DB ---",
        CYCLES, db_mb
    );
    println!(
        "Total wall time:       {:.2} s (avg {:.2} ms/cycle, {} dirty pages, {:.1} KiB delta)",
        cow_wall.as_secs_f64(),
        cow_wall.as_secs_f64() * 1000.0 / (CYCLES as f64),
        cow_dirty_pages,
        cow_delta_bytes as f64 / 1024.0
    );

    drop(conn);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}
