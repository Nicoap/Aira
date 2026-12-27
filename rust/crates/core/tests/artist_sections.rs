use aira_core::Catalog;

#[test]
#[ignore = "requires live public YouTube Music metadata"]
fn artist_sections() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = std::env::temp_dir().join(format!("aira-artist-{}", std::process::id()));
        let catalog = Catalog::new(&dir).unwrap();
        let results = catalog.search_all("Soltwine").await.unwrap();
        let artist = results
            .artists
            .iter()
            .find(|c| c.title.eq_ignore_ascii_case("Soltwine"))
            .unwrap();
        let detail = catalog.artist_details(&artist.id).await.unwrap();
        println!("tracks {}", detail.tracks.len());
        for section in detail.sections {
            println!("{} {}", section.title, section.cards.len());
        }
        let mut opened = 0;
        for kind in ["album", "single", "track", "video", "playlist", "artist"] {
            if catalog.artist_has_more(&artist.id, kind) {
                println!("opening {kind}");
                let page = catalog.album_more(&artist.id, kind).await.unwrap();
                println!("{kind} expanded {}", page.cards.len());
                assert!(!page.cards.is_empty());
                opened += 1;
            }
        }
        assert!(opened > 0);
    });
}
