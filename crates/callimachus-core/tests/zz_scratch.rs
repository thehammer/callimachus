#[path = "common/grounding_fixture.rs"]
mod fixture;
#[path = "common/propagation_adapter.rs"]
mod toy;

use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline};
use callimachus_core::types::Pass;
use callimachus_llm::DryRunProvider;
use fixture::*;
use std::sync::Arc;

#[tokio::test]
async fn scratch_scaling() {
    for n in [500usize, 1000, 2000] {
        let db = bare_game();
        import_facts(
            &db,
            GAME,
            vec![var_fact(
                "var.counter",
                "Frame counter",
                "confirmed",
                "0xFFFF0010",
                "wram",
            )],
        );
        add_entity(db.as_ref(), GAME, "RAM_ff0010", "variable", Some(0xff0010));
        for i in 0..n {
            let name = format!("FUN_{:08x}", 0x10000 + i);
            add_function_with_source(
                db.as_ref(),
                &name,
                None,
                &format!("void {name}(void)\n{{\n  return;\n}}\n"),
            );
            if i % 10 == 0 {
                add_edge(
                    db.as_ref(),
                    &format!("e{i}"),
                    &format!("game:{}", name.to_lowercase()),
                    "game:ram_ff0010",
                    "writes",
                );
            }
        }
        for pass in [Pass::Summarize, Pass::Purpose] {
            let llm = Arc::new(DryRunProvider::new());
            let mk = || IndexPipeline {
                db: db.clone(),
                adapter: toy::Toy::new(),
                llm: llm.clone(),
                embedder: None,
            };
            let opts = || IndexOptions {
                passes: vec![pass.clone()],
                concurrency: Some(4),
                ..Default::default()
            };
            mk().run(&game_corpus(&db), opts()).await.unwrap();
            let t = std::time::Instant::now();
            mk().run(&game_corpus(&db), opts()).await.unwrap();
            eprintln!("SCALE n={n} {pass} noop {:?}", t.elapsed());
        }
    }
}
