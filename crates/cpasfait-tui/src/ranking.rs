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
    /// [`Repo::ranking`]: the actionable tasks of all tabs, best first.
    pub fn new(repo: &Repo) -> anyhow::Result<Self> {
        let items = repo
            .ranking()?
            .into_iter()
            .map(|r| RankItem {
                id: r.task.id,
                tab: r.task.tab,
                tab_name: r.tab_name,
                title: r.task.title,
                context: r.path.join(" › "),
                score: r.score,
                due: r.task.due,
            })
            .collect();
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
