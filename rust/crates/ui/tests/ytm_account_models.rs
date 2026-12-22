//! Headless render checks for the YouTube Music account shelves/mixes models:
//! `home-rows` / `explore-rows` (struct with nested CardItem array), the
//! Explore shortcut chips, and the Library "Mixes for you" grid.

use aira_ui::{AppWindow, CardItem, GenreChip, HomeRowItem};
use slint::{ComponentHandle, ModelRc, VecModel};

fn card(title: &str, subtitle: &str) -> CardItem {
    CardItem {
        id: title.to_lowercase().replace(' ', "-").into(),
        title: title.into(),
        subtitle: subtitle.into(),
        artists: subtitle.into(),
        cover: slint::Image::default(),
        is_round: false,
        liked: false,
        disliked: false,
    }
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(std::rc::Rc::new(VecModel::from(items)))
}

fn row(title: &str, key: &str, cards: Vec<CardItem>) -> HomeRowItem {
    HomeRowItem {
        title: title.into(),
        list_key: key.into(),
        items: model(cards),
    }
}

fn snapshot(configure: impl FnOnce(&AppWindow)) -> (u32, Vec<slint::Rgba8Pixel>) {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_is_loading(false);
    configure(&ui);
    // Page-change starts the enter animation at 0 opacity; force the final frame.
    ui.show().expect("show window");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
    ui.set_page_enter(1.0);
    let shot = ui.window().take_snapshot().expect("render snapshot");
    (shot.width(), shot.as_slice().to_vec())
}

fn differing_pixels(a: &[slint::Rgba8Pixel], b: &[slint::Rgba8Pixel]) -> usize {
    a.iter()
        .zip(b.iter())
        .filter(|(x, y)| x.r != y.r || x.g != y.g || x.b != y.b || x.a != y.a)
        .count()
}

#[test]
fn account_home_explore_and_mix_models_render() {
    // The testing backend is process-global; keep all snapshots in one test.
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    let (_, base_home) = snapshot(|ui| {
        ui.set_active_page("home".into());
        ui.set_quick_title("Quick picks".into());
    });

    let (_, with_home_rows) = snapshot(|ui| {
        ui.set_active_page("home".into());
        ui.set_quick_title("Quick picks".into());
        ui.set_home_rows(model(vec![
            row(
                "Mixed for you",
                "home-row1",
                vec![card("My Mix 1", "Artist One, Artist Two")],
            ),
            row(
                "Listen again",
                "home-row2",
                vec![card("Last Song", "Artist Three")],
            ),
        ]));
    });
    assert!(
        differing_pixels(&base_home, &with_home_rows) > 500,
        "dynamic Home shelves must render cards (not an empty page)"
    );

    let (_, base_explore) = snapshot(|ui| {
        ui.set_active_page("explore".into());
    });
    let (_, with_explore) = snapshot(|ui| {
        ui.set_active_page("explore".into());
        ui.set_explore_shortcuts(model(vec![
            GenreChip {
                id: "0".into(),
                name: "New releases".into(),
            },
            GenreChip {
                id: "1".into(),
                name: "Charts".into(),
            },
        ]));
        ui.set_explore_rows(model(vec![row(
            "New albums & singles",
            "explore-row1",
            vec![card("Fresh Album", "Artist")],
        )]));
    });
    let explore_diff = differing_pixels(&base_explore, &with_explore);
    assert!(
        explore_diff > 100,
        "Explore page must render shortcuts and dynamic shelves (diff={explore_diff})"
    );

    let (_, base_library) = snapshot(|ui| {
        ui.set_active_page("library".into());
        ui.set_library_tab("mixes".into());
    });
    let (_, with_mixes) = snapshot(|ui| {
        ui.set_active_page("library".into());
        ui.set_library_tab("mixes".into());
        ui.set_account_mixes(model(vec![
            card("My Mix 1", "Artist One"),
            card("Energy Mix", "Upbeat songs"),
        ]));
    });
    assert!(
        differing_pixels(&base_library, &with_mixes) > 500,
        "Library Mixes tab must render account mixes"
    );

    let (_, base_albums) = snapshot(|ui| {
        ui.set_active_page("library".into());
        ui.set_library_tab("albums".into());
    });
    let (_, with_saved_albums) = snapshot(|ui| {
        ui.set_active_page("library".into());
        ui.set_library_tab("albums".into());
        ui.set_saved_albums(model(vec![
            card("Night Drive", "Neon Artist • 2021"),
            card("Two Artists", "Artist One, Artist Two • 2023"),
        ]));
    });
    assert!(
        differing_pixels(&base_albums, &with_saved_albums) > 500,
        "Library Saved albums tab must render saved album cards"
    );
}
