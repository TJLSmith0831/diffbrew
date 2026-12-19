use super::AppWorktreesHost;
use crate::*;
use diffbrew_core::WorktreeDetails;
use diffbrew_projects_ui::worktrees::{WorktreesHost, removal_review::open_force_removal_dialog};
use std::rc::Rc;

impl Diffbrew {
    pub(crate) fn confirm_force_worktree_removal(
        &mut self,
        details: WorktreeDetails,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host: Rc<dyn WorktreesHost> = Rc::new(AppWorktreesHost(cx.entity().downgrade()));
        open_force_removal_dialog(
            host,
            self.focus_ring.clone(),
            self.path.clone(),
            details,
            window,
            cx,
        );
    }
}
