//! The root keeps accepting events into its blocks while the screen shows
//! another agent's settled entries from the connection's Watch cache.

use super::*;

pub(super) struct Viewing {
    name: String,
    root: Vec<Block>,
    cached: Option<link::AgentTranscript>,
    running: bool,
}

impl App {
    pub fn viewed(&self) -> Option<&str> {
        self.viewing.as_ref().map(|view| view.name.as_str())
    }

    pub(super) fn root_blocks(&mut self) -> &mut Vec<Block> {
        match &mut self.viewing {
            Some(view) => &mut view.root,
            None => &mut self.blocks,
        }
    }

    fn reset_view(&mut self) {
        self.map = FrameMap::default();
        self.focus = Focus::Composer;
        self.focused = None;
        self.hover = None;
        self.press = None;
        self.clicked = false;
        self.selecting = false;
        self.selection = None;
        self.autoscroll = 0;
        self.pending_scroll = 0;
        self.scroll = Scroll::Tail;
        self.unseen = false;
        self.stream_rows = 0;
        self.anims.clear();
        self.dirty = true;
    }

    pub fn view_root(&mut self) {
        if let Some(view) = self.viewing.take() {
            self.blocks = view.root;
            self.reset_view();
        }
    }

    pub fn view_agent(&mut self, agents: Option<&link::Agents>, name: &str) {
        if name == "root" {
            self.view_root();
            return;
        }
        let Some(agents) = agents else {
            self.say("agents are unavailable in this session");
            return;
        };
        if agents.entry(name).is_none() {
            self.say(&format!("no agent called `{name}`"));
            return;
        }
        self.view_root();
        self.viewing = Some(Viewing {
            name: name.into(),
            root: std::mem::take(&mut self.blocks),
            cached: None,
            running: false,
        });
        self.reset_view();
        self.refresh_view(agents);
    }

    pub fn refresh_view(&mut self, agents: &link::Agents) {
        let Some(view) = self.viewing.take() else {
            return;
        };
        let Some(entry) = agents.entry(&view.name) else {
            // Enter during dictation promised to send to this child, not root.
            if let Some(dictation) = &mut self.dictation {
                dictation.send = false;
            }
            self.blocks = view.root;
            self.reset_view();
            self.say(&format!("{} is gone; back to root", view.name));
            return;
        };
        let cached = agents.transcript(&view.name);
        let running = kit::agent_running(&entry);
        if view.cached.as_ref().map(|c| c.revision) == cached.as_ref().map(|c| c.revision)
            && running == view.running
            && !self.blocks.is_empty()
        {
            self.viewing = Some(view);
            return;
        }
        let items = cached.as_ref().map_or(&[][..], |c| c.items.as_slice());
        let (mut blocks, _, _) = self.build(items, 0, running, Some(&entry));
        if let Some(previous) = &view.cached
            && items.starts_with(&previous.items)
        {
            let appended = &items[previous.items.len()..];
            if appended.iter().any(is_human) {
                self.follow_tail();
            } else if !appended.is_empty() && matches!(self.scroll, Scroll::At(..)) {
                self.unseen = true;
            }
            // A newly settled item need not disturb a selection or an expanded tool.
            for (old, new) in self.blocks.iter().zip(&mut blocks) {
                new.expanded = old.expanded;
            }
        } else {
            self.reset_view();
        }
        self.blocks = blocks;
        self.viewing = Some(Viewing {
            cached,
            running,
            ..view
        });
        self.dirty = true;
    }

    pub fn tell_viewed(&mut self, agents: Option<&link::Agents>, text: &str) {
        let Some(name) = self.viewed() else { return };
        match agents
            .ok_or_else(|| anyhow::anyhow!("agents unavailable"))
            .and_then(|agents| agents.tell(name, text))
        {
            Ok(()) => self.say(&format!("sent to {name}")),
            Err(error) => {
                self.composer.paste(text);
                self.command_error(format!("not sent, kept here: {error:#}"));
            }
        }
    }
}
