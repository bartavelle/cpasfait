//! `g`: the actionable tasks of all tabs, by decreasing score.

use cpasfait_core::score::Score;
use cpasfait_core::{Due, Repo, TabId, TaskId};

#[derive(Clone, Debug)]
pub struct RankItem {
    pub id: TaskId,
    pub tab: TabId,
    pub tab_name: String,
    pub title: String,
    /// Ancestors' titles, `A › B`.
    pub context: String,
    pub score: Score,
    pub due: Option<Due>,
}

#[derive(Clone, Debug)]
pub struct Ranking {
    pub items: Vec<RankItem>,
    pub selected: usize,
}

impl Ranking {
    /// What [`cpasfait_core::Tree::ranked`] gives for each tab, merged: by
    /// decreasing score, then earliest due date (none last), then tab order
    /// and each tab's own order.
    pub fn new(repo: &Repo) -> anyhow::Result<Self> {
        let mut items = vec![];
        let mut keys = vec![];
        for (tab_idx, tab) in repo.tabs()?.into_iter().enumerate() {
            let tree = repo.tree(tab.id)?;
            for (rank, (id, score)) in tree.ranked().into_iter().enumerate() {
                let Some(t) = tree.get(id) else { continue };
                let mut path = tree.path(id);
                path.pop();
                keys.push((std::cmp::Reverse(score.total()), t.due.is_none(), t.due, tab_idx, rank));
                items.push(RankItem {
                    id,
                    tab: tab.id,
                    tab_name: tab.name.clone(),
                    title: t.title.clone(),
                    context: path.join(" › "),
                    score,
                    due: t.due,
                });
            }
        }
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by_key(|&i| keys[i]);
        let mut items: Vec<Option<RankItem>> = items.into_iter().map(Some).collect();
        let items = order.into_iter().filter_map(|i| items[i].take()).collect();
        Ok(Ranking { items, selected: 0 })
    }

    pub fn move_selection(&mut self, by: isize) {
        if self.items.is_empty() {
            return;
        }
        let last = self.items.len() as isize - 1;
        self.selected = (self.selected as isize + by).clamp(0, last) as usize;
    }

    pub fn chosen(&self) -> Option<&RankItem> {
        self.items.get(self.selected)
    }
}
