//! Filter the original models so loading artwork and rating changes propagate to matches.
use crate::{AppWindow, CardItem, LocalSearch};
use slint::{ComponentHandle, FilterModel, Model, ModelRc};

type Cards = ModelRc<CardItem>;
type Matches = FilterModel<Cards, Box<dyn Fn(&CardItem) -> bool>>;

fn normalize(value: &str) -> String {
    value.to_lowercase().replace('ё', "е")
}

fn filter(cards: Cards, query: &str) -> Cards {
    let text = normalize(query);
    let terms: Vec<_> = text.split_whitespace().map(str::to_owned).collect();
    if terms.is_empty() {
        return cards;
    }
    let matches = move |card: &CardItem| {
        let fields = normalize(&format!(
            "{} {} {}",
            card.title, card.artists, card.subtitle
        ));
        terms.iter().all(|term| fields.contains(term))
    };
    ModelRc::new(Matches::new(cards, Box::new(matches)))
}

/// Preserve distinct occurrences of the same track when a queue is filtered.
pub fn source_index(view: &Cards, row: usize) -> Option<usize> {
    if row >= view.row_count() {
        return None;
    }
    Some(match view.as_any().downcast_ref::<Matches>() {
        Some(matches) => matches.unfiltered_row(row),
        None => row,
    })
}

fn visible_index(view: &Cards, source: i32) -> i32 {
    let Some(matches) = view.as_any().downcast_ref::<Matches>() else {
        return source;
    };
    if source < 0 {
        return -1;
    }
    // Filtering preserves source order, including duplicates.
    let (mut lo, mut hi) = (0, matches.row_count());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match matches.unfiltered_row(mid).cmp(&(source as usize)) {
            std::cmp::Ordering::Equal => return mid as i32,
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    -1
}

pub fn install(ui: &AppWindow) {
    let search = ui.global::<LocalSearch>();
    search.on_filter_cards(|cards, query| filter(cards, &query));
    search.on_source_row(|view, row| {
        usize::try_from(row)
            .ok()
            .and_then(|row| source_index(&view, row))
            .map_or(-1, |index| index as i32)
    });
    search.on_visible_row(|view, source| {
        view.model_tracker().track_row_count_changes();
        visible_index(&view, source)
    });
    search.set_installed(true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::VecModel;
    use std::rc::Rc;

    fn card(id: &str, title: &str) -> CardItem {
        CardItem {
            id: id.into(),
            title: title.into(),
            artists: "Семён".into(),
            ..Default::default()
        }
    }

    #[test]
    fn filtered_rows_track_duplicates_and_live_source_edits() {
        let source = Rc::new(VecModel::from(vec![
            card("a", "One"),
            card("b", "Two"),
            card("a", "One"),
        ]));
        let view = filter(source.clone().into(), "  СЕМЕН  one ");
        assert_eq!(view.row_count(), 2);
        assert_eq!(source_index(&view, 1), Some(2));
        assert_eq!(visible_index(&view, 2), 1);
        assert_eq!(visible_index(&view, 1), -1);
        source.remove(0);
        assert_eq!(source_index(&view, 0), Some(1));
        source.set_row_data(1, card("a", "Renamed"));
        assert_eq!(view.row_count(), 0);
        assert_eq!(source_index(&view, 0), None);
        source.push(card("d", "One"));
        assert_eq!(source_index(&view, 0), Some(2));
        let all: Cards = source.into();
        assert_eq!(filter(all.clone(), "  "), all);
    }
}
