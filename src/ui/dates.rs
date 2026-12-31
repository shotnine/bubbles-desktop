//! Going to a day of the open chat, or to its beginning.

use super::*;

/// The first moment of a day, and that of the next, in milliseconds. Months
/// count from 1.
fn day(year: i32, month: i32, day: i32) -> Option<(i64, i64)> {
    let start = glib::DateTime::from_local(year, month, day, 0, 0, 0.0).ok()?;
    Some((start.to_unix() * 1000, start.add_days(1).ok()?.to_unix() * 1000))
}

impl Ui {
    /// The calendar behind the button in the header.
    pub(super) fn install_dates(&self, button: &gtk::MenuButton) {
        let ui = self.clone();
        button.set_create_popup_func(move |button| {
            let popover = gtk::Popover::new();
            let column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
            let calendar = gtk::Calendar::new();
            let shown = Rc::new(Cell::new((0, 0)));
            // Days with messages are marked.
            let mark = {
                let (ui, shown) = (ui.clone(), shown.clone());
                move |calendar: &gtk::Calendar| {
                    let at = calendar.date();
                    let month = (at.year(), at.month());
                    shown.set(month);
                    calendar.clear_marks();
                    let Some(chat) = ui.open_summary.borrow().as_ref().map(|c| c.id) else { return };
                    let next = if month.1 == 12 { (month.0 + 1, 1) } else { (month.0, month.1 + 1) };
                    let (Some((from, _)), Some((to, _))) = (day(month.0, month.1, 1), day(next.0, next.1, 1)) else { return };
                    let store = ui.store.clone();
                    let (calendar, shown) = (calendar.downgrade(), shown.clone());
                    gtk_bridge::spawn(async move { store.days_with_messages(chat, from, to).await }, move |days| {
                        let Some(calendar) = calendar.upgrade().filter(|_| shown.get() == month) else { return };
                        days.unwrap_or_default().into_iter().for_each(|d| calendar.mark_day(d));
                    });
                }
            };
            mark(&calendar);
            let (ui2, pop) = (ui.clone(), popover.downgrade());
            calendar.connect_day_selected(move |calendar| {
                let at = calendar.date();
                // Going through the months selects days as well.
                if shown.get() != (at.year(), at.month()) {
                    return mark(calendar);
                }
                if let Some((from, to)) = day(at.year(), at.month(), at.day_of_month()) {
                    ui2.go_to_time(from, to);
                }
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
            });
            column.append(&calendar);
            let row = gtk::Box::builder().spacing(6).homogeneous(true).build();
            for (name, oldest) in [("Oldest Message", true), ("Newest Message", false)] {
                let go = gtk::Button::builder().label(name).build();
                let (ui, pop) = (ui.clone(), popover.downgrade());
                go.connect_clicked(move |_| {
                    if oldest {
                        ui.go_to_time(0, 0);
                    } else {
                        ui.show_latest();
                    }
                    if let Some(pop) = pop.upgrade() {
                        pop.popdown();
                    }
                });
                row.append(&go);
            }
            column.append(&row);
            popover.set_child(Some(&column));
            button.set_popover(Some(&popover));
        });
    }

    /// Show the first message from `from` until `to`, or the one closest to it.
    fn go_to_time(&self, from: i64, to: i64) {
        let Some(chat) = self.open_summary.borrow().as_ref().map(|c| c.id) else { return };
        let (store, ui) = (self.store.clone(), self.clone());
        gtk_bridge::spawn(async move { store.message_near(chat, from, to).await }, move |found| match found {
            Ok(Some(guid)) if ui.open_summary.borrow().as_ref().is_some_and(|c| c.id == chat) => ui.jump_to_message(&guid),
            Ok(_) => {}
            Err(e) => log::warn!("cannot look for a day: {e:#}"),
        });
    }

    /// While an old part of the chat is shown: the messages after it, once its
    /// end is near.
    pub(super) fn maybe_load_newer(&self) {
        let Some(after) = *self.page_newest.borrow() else { return };
        let Some(chat) = self.open_summary.borrow().clone() else { return };
        if self.newer_loading.replace(true) {
            return;
        }
        let (store, ui) = (self.store.clone(), self.clone());
        gtk_bridge::spawn(async move { store.page_end(chat.id, after, PAGE_SIZE).await }, move |end| {
            ui.newer_loading.set(false);
            let same = ui.open_summary.borrow().as_ref().is_some_and(|c| c.id == chat.id) && *ui.page_newest.borrow() == Some(after);
            let end = match end {
                Ok(end) if same => end,
                Ok(_) => return,
                Err(e) => return log::warn!("cannot load newer messages: {e:#}"),
            };
            ui.latest_pill.set_visible(end.is_some());
            let done = end.is_none();
            *ui.page_newest.borrow_mut() = end;
            ui.reading_on.set(true);
            ui.reload_messages(chat.id, chat.is_group);
            if done {
                // Everything up to now is here.
                ui.maybe_send_read(&chat);
            }
        });
    }

    /// The open chat is the marked one. GTK marks whatever the pointer is over.
    pub(super) fn mark_open_row(&self) {
        let (Ok(open), Ok(shown)) = (self.open_summary.try_borrow(), self.shown.try_borrow()) else { return };
        let row = open.as_ref().and_then(|open| super::chat_list::row_of_chat(&shown, open.id));
        drop((open, shown));
        let row = row.filter(|r| *r < self.chat_model.n_items()).unwrap_or(gtk::INVALID_LIST_POSITION);
        if self.chat_selection_model.selected() != row {
            self.chat_selection_model.set_selected(row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_ends_where_the_next_begins() {
        let (from, to) = day(2026, 12, 31).unwrap();
        assert_eq!(day(2027, 1, 1).unwrap().0, to);
        // 23 to 25 hours, where clocks change.
        assert!((82_800_000..=90_000_000).contains(&(to - from)));
        assert!(day(2026, 2, 30).is_none());
    }
}
