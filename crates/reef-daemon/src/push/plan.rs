//! Which of the board's needs-you-now items are news (R3.40, ADR 0119): the
//! rule the desktop app's banners follow, over the raise ledger. The plan is
//! pure, so a test needs no daemon, and the sender is its only caller.
//!
//! One to three news items are one message each; more are one summary that
//! opens `/`. The first ready board after a subscription, and a board from
//! another raise epoch, are quiet: the cursor moves past everything. A crash
//! between a send and its cursor write sends once more, because the raise is
//! still above the cursor.

use crate::db::push::Cursor;

/// One needs-you-now item that is news.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct News {
    /// The item's key.
    pub key: String,
    /// The repository.
    pub repo_id: String,
    /// The daemon's headline.
    pub headline: String,
    /// Its raise.
    pub raise: u64,
}

/// What one pass sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Nothing: the first board, another epoch, or no raise above the
    /// cursor.
    Quiet,
    /// One message per item, in raise order.
    Items(Vec<News>),
    /// One summary over every item, which opens `/`.
    Summary(Vec<News>),
}

impl Plan {
    /// The news the plan carries, if any.
    pub(crate) fn news(&self) -> &[News] {
        match self {
            Plan::Quiet => &[],
            Plan::Items(news) | Plan::Summary(news) => news,
        }
    }
}

/// The cursor a pass leaves: `None` when the row's cursor should not move.
/// The first ready board and another epoch move it to `board_through`
/// without sending anything; a sent message moves it to the newest news it
/// covered.
pub(crate) fn plan(
    ready: bool,
    epoch: &str,
    cursor: Option<&Cursor>,
    board_through: u64,
    items: impl Iterator<Item = News>,
) -> (Plan, Option<Cursor>) {
    if !ready {
        return (Plan::Quiet, None);
    }
    let Some(cursor) = cursor.filter(|cursor| cursor.epoch == epoch) else {
        return (
            Plan::Quiet,
            Some(Cursor {
                epoch: epoch.to_owned(),
                through: board_through,
            }),
        );
    };
    let mut news: Vec<News> = items.filter(|item| item.raise > cursor.through).collect();
    news.sort_by(|a, b| (a.raise, &a.key).cmp(&(b.raise, &b.key)));
    if news.is_empty() {
        return (Plan::Quiet, None);
    }
    let through = news.iter().map(|item| item.raise).max().unwrap_or(0);
    let next = Cursor {
        epoch: epoch.to_owned(),
        through,
    };
    let plan = if news.len() > SUMMARY_OVER {
        Plan::Summary(news)
    } else {
        Plan::Items(news)
    };
    (plan, Some(next))
}

/// More than this many news items in one pass are one summary.
pub(crate) const SUMMARY_OVER: usize = 3;

#[cfg(test)]
mod tests {
    use super::*;

    fn news(key: &str, raise: u64) -> News {
        News {
            key: key.to_owned(),
            repo_id: "a3dda866c7e8f343".to_owned(),
            headline: format!("Needs you ({key})"),
            raise,
        }
    }

    fn cursor(through: u64) -> Cursor {
        Cursor {
            epoch: "e".to_owned(),
            through,
        }
    }

    fn run(
        ready: bool,
        epoch: &str,
        at: Option<&Cursor>,
        through: u64,
        items: &[News],
    ) -> (Plan, Option<Cursor>) {
        plan(ready, epoch, at, through, items.iter().cloned())
    }

    #[test]
    fn one_three_and_four_items() {
        let items = [news("a", 1), news("b", 2), news("c", 3), news("d", 4)];
        for count in [1, 3] {
            let (plan, next) = run(true, "e", Some(&cursor(0)), 4, &items[..count]);
            assert!(matches!(plan, Plan::Items(_)), "{count}: {plan:?}");
            assert_eq!(plan.news().len(), count);
            assert_eq!(next.unwrap().through, u64::try_from(count).unwrap());
        }
        let (plan, next) = run(true, "e", Some(&cursor(0)), 4, &items);
        assert!(matches!(plan, Plan::Summary(_)));
        assert_eq!(plan.news().len(), 4);
        assert_eq!(next.unwrap().through, 4);
    }

    #[test]
    fn the_first_board_is_quiet_and_moves_past_everything() {
        let (plan, next) = run(true, "e", None, 9, &[news("a", 7), news("b", 9)]);
        assert_eq!(plan, Plan::Quiet);
        assert_eq!(next, Some(cursor(9)));
        let (plan, next) = run(false, "e", None, 9, &[news("a", 7)]);
        assert_eq!(plan, Plan::Quiet);
        assert_eq!(next, None, "a board that is not ready moves nothing");
    }

    #[test]
    fn another_epoch_is_quiet() {
        let (plan, next) = run(
            true,
            "restored",
            Some(&cursor(4)),
            9,
            &[news("a", 7), news("b", 9)],
        );
        assert_eq!(plan, Plan::Quiet);
        assert_eq!(
            next,
            Some(Cursor {
                epoch: "restored".to_owned(),
                through: 9
            })
        );
    }

    #[test]
    fn a_revised_proposal_is_news_and_an_answered_item_is_not() {
        let sent = [news("proposal:a", 2), news("help:b", 3)];
        let (plan, next) = run(true, "e", Some(&cursor(0)), 3, &sent);
        assert_eq!(plan.news().len(), 2);
        let at = next.unwrap();
        // The same items are not news twice.
        let (plan, next) = run(true, "e", Some(&at), 3, &sent);
        assert_eq!(plan, Plan::Quiet);
        assert_eq!(next, None);
        // A revision raises the proposal again.
        let revised = [news("proposal:a", 5), news("help:b", 3)];
        let (plan, next) = run(true, "e", Some(&at), 5, &revised);
        assert_eq!(plan.news(), [news("proposal:a", 5)]);
        assert_eq!(next.unwrap().through, 5);
        // An answered item is gone from the board, so its raise never sends.
        let answered = [news("proposal:a", 5)];
        let (plan, _) = run(true, "e", Some(&cursor(3)), 5, &answered);
        assert_eq!(plan.news(), [news("proposal:a", 5)]);
    }

    #[test]
    fn a_raise_of_zero_is_not_news() {
        let (plan, next) = run(true, "e", Some(&cursor(0)), 0, &[news("a", 0)]);
        assert_eq!(plan, Plan::Quiet);
        assert_eq!(next, None);
    }

    #[test]
    fn news_is_in_raise_order() {
        let items = [news("c", 9), news("a", 4), news("b", 7)];
        let (plan, _) = run(true, "e", Some(&cursor(0)), 9, &items);
        let keys: Vec<&str> = plan.news().iter().map(|item| item.key.as_str()).collect();
        assert_eq!(keys, ["a", "b", "c"]);
    }
}
