//! Shows that run from one year into the next.
//!
//! Such a show has a row in each year's tracker. The rows are one title: they share everything apart from
//! where each is filed, so a change to one is a change to all. Each keeps its own ID, because while Notion
//! is in use each has a page of its own there.

use crate::{
    App,
    activity::Change,
    auth::{User, now},
    crypto,
    db::{int, text},
    edit::flat,
    error::{Fail, Res},
    store::{Kept, Title},
    tracker::{Content, Tracker, Values, quarter_year},
    vals,
};
use std::collections::{BTreeMap, HashMap, HashSet};

/// The fields that say where a row is filed, and so differ between the years.
pub const FILED: [&str; 2] = ["Quarter", "Year"];

/// Who the activity list names for what nobody asked for.
const APP: &str = "The app";

fn filed(name: &str) -> bool {
    FILED.contains(&name)
}

/// Everything of theirs apart from where it is filed, which stays mine.
fn shared<V: Clone>(mine: &BTreeMap<String, V>, theirs: &BTreeMap<String, V>) -> BTreeMap<String, V> {
    let (theirs, mine) = (theirs.iter().filter(|(k, _)| !filed(k)), mine.iter().filter(|(k, _)| filed(k)));
    theirs.chain(mine).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// A value the way the activity list shows it.
pub fn whole(v: Option<&Kept>) -> String {
    match v {
        Some(Kept::Plain(Content::Many(v))) => v.join(", "),
        Some(Kept::Plain(Content::Range { start, end })) => end.as_ref().map_or(start.clone(), |e| format!("{start} to {e}")),
        Some(Kept::Plain(c)) => flat(Some(c)),
        Some(Kept::Rich(r)) => r.iter().map(|r| r.text.as_str()).collect(),
        None => String::new(),
    }
}

/// What tells one season of a show from another, worked out once because every title is compared with every other.
struct Key {
    title: String,
    season: String,
    item: String,
    source: String,
    dates: Option<(jiff::civil::Date, jiff::civil::Date)>,
}

impl Key {
    fn of(t: &Title) -> Self {
        let dates = t.start().map(|s| (s, t.end().unwrap_or(s)));
        Self { title: t.one("Title").trim().to_lowercase(), season: t.one("Season"), item: t.item.clone(), source: t.source.clone(), dates }
    }

    fn same_season(&self, o: &Key) -> bool {
        (!self.item.is_empty() && self.item == o.item) || (!self.season.is_empty() && self.season == o.season && !self.title.is_empty() && self.title == o.title)
    }

    /// A show can also come back under the same season label, so the dates must meet too.
    fn one_run(&self, o: &Key) -> bool {
        self.same_season(o)
            && match (self.dates, o.dates) {
                (Some(a), Some(b)) => a.0 <= b.1 && b.0 <= a.1,
                (a, b) => a.is_none() && b.is_none(),
            }
    }
}

impl Title {
    pub fn is_show(&self) -> bool {
        self.one("Category") == "Television"
    }

    /// The years it airs in. A movie's dates are only its opening week, so it has just the one.
    fn years(&self) -> Option<std::ops::RangeInclusive<i64>> {
        let (start, end) = (self.start()?.year() as i64, self.end()?.year() as i64);
        // No season runs longer, and a mistyped year shouldn't fill a decade of trackers.
        Some(start..=if self.is_show() { end.clamp(start, start + 3) } else { start })
    }

    /// Files it by its start date, as the Lorehounds do: in the later year, under Q1 of “2026-2027”.
    fn file(&mut self, year: i64) {
        let Some(start) = self.start() else {
            return self.set("Year", &Content::One(year.to_string()));
        };
        let (quarter, both) = quarter_year(start, year);
        for (name, v) in [("Quarter", quarter), ("Year", both)] {
            if !self.by_hand.iter().any(|h| h == name) {
                self.set(name, &Content::One(v));
            }
        }
    }

    /// Takes over everything the rows share from the row that just changed.
    fn follow(&mut self, from: &Title, year: Option<i64>) {
        let moved = self.data.get("Air Dates") != from.data.get("Air Dates");
        self.data = shared(&self.data, &from.data);
        self.updates = from.updates.iter().filter(|(k, _)| !filed(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        self.ignored = shared(&self.ignored, &from.ignored);
        self.by_hand = from.by_hand.iter().filter(|h| !filed(h)).chain(self.by_hand.iter().filter(|h| filed(h))).cloned().collect();
        self.seen = from.seen.as_ref().map(|s| {
            let mut seen = shared(self.seen.as_ref().unwrap_or(&Values::new()), s);
            if let (Some(year), Some(Content::Range { start, .. })) = (year, s.get("Air Dates"))
                && let Ok(start) = start.parse()
            {
                let (quarter, both) = quarter_year(start, year);
                seen.extend([("Quarter".into(), Content::One(quarter)), ("Year".into(), Content::One(both))]);
            }
            seen
        });
        (self.item, self.facts, self.episodes) = (from.item.clone(), from.facts.clone(), from.episodes.clone());
        (self.cover, self.poster, self.icon, self.videos) = (from.cover.clone(), from.poster.clone(), from.icon.clone(), from.videos.clone());
        self.checked = from.checked;
        if let Some(year) = year.filter(|_| moved) {
            self.file(year);
        }
    }

    /// Fills this one's blanks from the other and returns what the other had that is lost: field, value kept, value replaced.
    fn absorb(&mut self, other: &Title) -> Vec<Change> {
        let mut lost = vec![];
        for (name, theirs) in other.data.iter().filter(|(n, _)| !filed(n)) {
            let (kept, gone) = (whole(self.data.get(name)), whole(Some(theirs)));
            if kept.is_empty() {
                self.data.insert(name.clone(), theirs.clone());
                if other.by_hand.contains(name) && !self.by_hand.contains(name) {
                    self.by_hand.push(name.clone());
                }
            } else if kept != gone {
                lost.push(Change::between(name, kept, gone, ""));
            }
        }
        for (name, mine, theirs) in [("Artwork", &mut self.cover, &other.cover), ("Icon", &mut self.icon, &other.icon)] {
            if mine.is_empty() {
                mine.clone_from(theirs);
            } else if !theirs.is_empty() && mine != theirs {
                lost.push(Change::between(name, mine.clone(), theirs.clone(), ""));
            }
        }
        if self.videos.is_empty() {
            self.videos.clone_from(&other.videos);
        } else if !other.videos.is_empty() && self.videos != other.videos {
            lost.push(Change::between("Videos", self.videos.join("\n"), other.videos.join("\n"), ""));
        }
        if self.item.is_empty() {
            self.item.clone_from(&other.item);
        }
        lost
    }
}

/// The rows to join, by position: those of one run, each in a different year. Anything less certain is left alone.
fn pairs(all: &[Title]) -> Vec<Vec<usize>> {
    let keys: Vec<Key> = all.iter().map(Key::of).collect();
    let mut done: HashSet<usize> = HashSet::new();
    let mut out = vec![];
    for i in 0..all.len() {
        if done.contains(&i) {
            continue;
        }
        let group: Vec<usize> = (i..all.len()).filter(|j| *j == i || (!done.contains(j) && keys[i].one_run(&keys[*j]))).collect();
        done.extend(&group);
        let years: HashSet<&str> = group.iter().map(|j| keys[*j].source.as_str()).collect();
        let joined = !all[i].run.is_empty() && group.iter().all(|j| all[*j].run == all[i].run);
        // With two in one year, nothing says which of them the other year's belongs to.
        if group.len() > 1 && years.len() == group.len() && !joined {
            out.push(group);
        }
    }
    out
}

/// One line of the activity list.
pub struct Happened {
    pub at: i64,
    pub who: String,
    pub what: String,
    /// The title in the trash that this action put there.
    pub restores: Option<String>,
    pub changes: Vec<Change>,
}

/// The ID at the end of an entry about a removal. Other entries can end in an ID too, such as those about adding a title.
pub fn removal(what: &str) -> Option<&str> {
    let removed = ["Removed “", "Moved a row to the trash (", "Took “"].iter().any(|x| what.starts_with(x));
    what.strip_suffix(')').filter(|_| removed)?.rsplit_once('(').map(|(_, id)| id)
}

impl App {
    /// The same show's rows in other years, including any in the trash.
    pub async fn siblings(&self, t: &Title) -> Res<Vec<Title>> {
        if t.run.is_empty() { Ok(vec![]) } else { self.of_run(&t.run, &t.id).await }
    }

    /// The other years a title is listed in, with its page there, oldest first.
    pub async fn also_listed(&self, t: &Title) -> Res<Vec<(i64, String)>> {
        let years = self.trackers().await?;
        let rows = self.siblings(t).await?;
        let mut out: Vec<(i64, String)> = rows.into_iter().filter(|x| x.removed == 0).filter_map(|x| Some((years.iter().find(|y| y.source == x.source)?.year, x.id))).collect();
        out.sort();
        Ok(out)
    }

    /// Where to go instead of a title that was taken off one year because its dates moved.
    pub async fn moved_to(&self, id: &str) -> Res<Option<String>> {
        let Some(t) = self.find_title(id).await?.filter(|t| t.removed > 0) else { return Ok(None) };
        Ok(self.siblings(&t).await?.into_iter().find(|x| x.removed == 0).map(|x| x.id))
    }

    /// Brings a title's other rows in line with it.
    pub async fn pass_on(&self, t: &Title) -> Res<()> {
        let years = self.trackers().await?;
        for mut x in self.siblings(t).await?.into_iter().filter(|x| x.removed == 0) {
            x.follow(t, years.iter().find(|y| y.source == x.source).map(|y| y.year));
            self.learn_options(&x.values()).await?;
            self.write_title(&x).await?;
        }
        Ok(())
    }

    pub async fn mark_removed(&self, id: &str, when: i64) -> Res<()> {
        self.db().run("UPDATE titles SET removed = ? WHERE id = ?", vals![when, id]).await?;
        if when > 0 {
            // Otherwise the search page would go on saying that it's in the tracker.
            self.db().run("DELETE FROM entries WHERE page_id = ?", vals![id]).await?;
        }
        self.changed.notify_one();
        Ok(())
    }

    /// The rows that were put in the trash together with this one, itself first.
    pub async fn thrown_together(&self, t: Title) -> Res<Vec<Title>> {
        let others = self.siblings(&t).await?;
        let when = t.removed;
        Ok(std::iter::once(t).chain(others.into_iter().filter(|x| x.removed == when)).collect())
    }

    /// Puts a title in the trash or takes it back out, in every year it's listed in.
    pub async fn throw_away(&self, id: &str, yes: bool) -> Res<()> {
        let _only = self.editing.lock().await;
        let Some(t) = self.find_title(id).await?.filter(|t| (t.removed == 0) == yes) else { return Ok(()) };
        // Rows that go together get the same moment, which is how they are found again.
        let when = if yes { now() } else { 0 };
        for x in self.thrown_together(t.clone()).await? {
            self.mark_removed(&x.id, when).await?;
        }
        if !yes {
            self.catch_up_with_run(&t).await?;
        }
        Ok(())
    }

    /// A row can come out of the trash after the others have changed, and then takes over their values.
    async fn catch_up_with_run(&self, t: &Title) -> Res<()> {
        match self.siblings(t).await?.into_iter().filter(|x| x.removed == 0).max_by_key(|x| x.checked) {
            Some(live) => self.save_title(&live).await,
            None => Ok(()),
        }
    }

    pub async fn restore(&self, by: &User, id: &str) -> Res<()> {
        let _only = self.editing.lock().await;
        let t = self.find_title(id).await?.filter(|t| t.removed > 0).ok_or_else(|| Fail::new(404, "That title isn't in the trash."))?;
        let years = self.trackers().await?;
        let mut back = self.thrown_together(t.clone()).await?;
        back.retain(|x| years.iter().any(|y| y.source == x.source));
        if back.is_empty() {
            // Its year was removed in the meantime, and would have a new ID even if it was added again.
            let starts = t.start().map(|d| d.year() as i64);
            let home =
                years.iter().find(|x| Some(x.year) == starts).or(years.iter().find(|x| x.main)).ok_or_else(|| Fail::bad("Add a year first, so there's somewhere to put it."))?;
            back.push(Title { source: home.source.clone(), ..t.clone() });
        }
        for mut x in back {
            x.removed = 0;
            self.write_title(&x).await?;
        }
        self.catch_up_with_run(&t).await?;
        self.changed.notify_one();
        self.record(&by.name, &format!("Restored “{}” from the trash", t.one("Title"))).await;
        Ok(())
    }

    /// The trash as people see it, with a show that was removed from several years listed once.
    pub async fn thrown(&self) -> Res<Vec<(Title, Vec<i64>)>> {
        let years = self.trackers().await?;
        let mut out: Vec<(Title, Vec<i64>)> = vec![];
        for t in self.trash().await? {
            let year = years.iter().find(|y| y.source == t.source).map(|y| y.year);
            match out.iter_mut().find(|(x, _)| !t.run.is_empty() && (&x.run, x.removed) == (&t.run, t.removed)) {
                Some((_, all)) => all.extend(year),
                None => out.push((t, year.into_iter().collect())),
            }
        }
        out.iter_mut().for_each(|(_, y)| y.sort_unstable());
        Ok(out)
    }

    // ---- Activity ----

    /// The latest actions, newest first, with the title each removal can still bring back.
    pub async fn activity(&self) -> Res<Vec<Happened>> {
        let mut gone: HashSet<String> = if self.own() { self.trash().await?.into_iter().map(|t| t.id).collect() } else { HashSet::new() };
        let rows =
            self.db().rows("SELECT a.happened, a.who, a.what, c.data FROM activity a LEFT JOIN activity_changes c ON c.id = a.id ORDER BY a.happened DESC LIMIT 200", &[]).await?;
        Ok(rows
            .iter()
            .map(|r| {
                let what = text(r, "what");
                // Taken out of the set once used, so a title that was removed twice is offered at its latest removal only.
                let restores = removal(&what).and_then(|id| gone.take(id));
                Happened { at: int(r, "happened"), who: text(r, "who"), what, restores, changes: crate::db::parsed(&text(r, "data")) }
            })
            .collect())
    }

    // ---- Years ----

    /// Whether a year without a tracker gets one as soon as a title needs it. While Notion is in use a new
    /// year has to be set up there first, and years far away are more likely a slip than a plan.
    pub async fn makes_year(&self, year: i64) -> Res<bool> {
        let this = crate::dates::today().year() as i64;
        Ok(self.own() && (this..=this + 2).contains(&year) && !self.in_step().await? && !self.trackers().await?.is_empty())
    }

    /// Puts the shows that run into a new year in its tracker.
    pub async fn fill_year(&self, by: &User, t: &Tracker) -> Res<()> {
        let mut seen = HashSet::new();
        for x in self.all_titles().await? {
            if x.is_show() && x.years().is_some_and(|y| y.contains(&t.year)) && (x.run.is_empty() || seen.insert(x.run.clone())) {
                self.bridge(by, &x.id, t).await?;
            }
        }
        Ok(())
    }

    /// Lists a show in another year as well.
    async fn bridge(&self, by: &User, id: &str, to: &Tracker) -> Res<()> {
        let mut t = self.own_title(id).await?;
        let others = self.siblings(&t).await?;
        if t.source == to.source || others.iter().any(|x| x.removed == 0 && x.source == to.source) {
            return Ok(());
        }
        let name = t.one("Title");
        if let Some(old) = others.iter().find(|x| x.source == to.source) {
            // It was in that year before its dates moved away and back.
            self.mark_removed(&old.id, 0).await?;
            self.save_title(&t).await?;
            self.record(&by.name, &format!("Put “{name}” back in {}, because it runs into {} again", to.name, to.year)).await;
            return Ok(());
        }
        let key = Key::of(&t);
        let there: Vec<Title> = self.own_titles(&to.source).await?.into_iter().filter(|x| Key::of(x).same_season(&key)).collect();
        if let Some(twin) = there.first() {
            // Someone put it there by hand. With several, or other dates, nothing says that it's the same one.
            let theirs = Key::of(twin);
            let same = theirs.dates.is_none() || key.dates.is_none() || theirs.one_run(&key);
            if there.len() == 1 && same && self.siblings(twin).await?.iter().all(|x| x.removed > 0) {
                if t.run.is_empty() {
                    t.run = crypto::id();
                }
                let lost: Vec<Change> = t.absorb(twin).into_iter().map(|c| Change { from: to.year.to_string(), ..c }).collect();
                self.db().run("UPDATE titles SET run = ? WHERE id = ?", vals![&t.run, &twin.id]).await?;
                self.save_title(&t).await?;
                self.record_changes(&by.name, &format!("Joined “{name}” with its entry in {}", to.name), &lost).await;
            }
            return Ok(());
        }
        if t.run.is_empty() {
            t.run = crypto::id();
        }
        let mut x = Title { notes: String::new(), ..t.clone() };
        (x.id, x.source, x.created) = (Title::new("").id, to.source.clone(), now());
        x.by_hand.retain(|h| !filed(h));
        x.updates.retain(|k, _| !filed(k));
        x.file(to.year);
        self.learn_options(&x.values()).await?;
        self.write_title(&x).await?;
        self.save_title(&t).await?;
        self.record(&by.name, &format!("Added “{name}” to {} as well, because it airs in {}", to.name, to.year)).await;
        Ok(())
    }

    /// After a title's dates changed, and before anyone else may change it: gives a show a row in every year it airs in, and takes away those in years it no longer does.
    pub async fn spread(&self, by: &User, id: &str) -> Res<()> {
        let t = self.own_title(id).await?;
        let Some(airs) = t.years().filter(|_| t.is_show()) else { return Ok(()) };
        for year in airs.clone() {
            let known = self.trackers().await?.into_iter().find(|x| x.year == year);
            match known {
                Some(x) => self.bridge(by, id, &x).await?,
                None if self.makes_year(year).await? => drop(self.add_year(by, year).await?),
                None => {}
            }
        }
        let t = self.own_title(id).await?;
        let years = self.trackers().await?;
        let rows: Vec<Title> = self.siblings(&t).await?.into_iter().filter(|x| x.removed == 0).chain([t]).collect();
        let (stay, go): (Vec<_>, Vec<_>) = rows.iter().partition(|x| years.iter().any(|y| y.source == x.source && airs.contains(&y.year)));
        if stay.is_empty() {
            return Ok(());
        }
        for x in go {
            self.mark_removed(&x.id, now()).await?;
            let from = years.iter().find(|y| y.source == x.source).map(|y| y.name.as_str()).unwrap_or_default();
            self.record(&by.name, &format!("Took “{}” off {from}, because its new dates are outside that year. It's in the trash. ({})", x.one("Title"), x.id)).await;
        }
        Ok(())
    }

    /// Lists a title in exactly these years, whatever its dates say. That lasts until its dates change.
    /// Returns the ID of a row it still has, which is this one unless its year was left out.
    pub async fn list_in(&self, by: &User, id: &str, wanted: &[i64]) -> Res<String> {
        if wanted.is_empty() {
            return Err(Fail::bad("Choose at least one year to list it in."));
        }
        let _only = self.editing.lock().await;
        let years = self.trackers().await?;
        if let Some(y) = wanted.iter().find(|w| !years.iter().any(|y| y.year == **w)) {
            return Err(Fail::bad(format!("There's no {y} tracker yet.")));
        }
        let to: Vec<&Tracker> = years.iter().filter(|y| wanted.contains(&y.year)).collect();
        let t = self.own_title(id).await?;
        let name = t.one("Title");
        let named = |source: &str| years.iter().find(|y| y.source == source).map(|y| y.name.clone()).unwrap_or_default();
        let others = self.siblings(&t).await?;
        let key = Key::of(&t);
        let mut go: Vec<Title> = others.iter().filter(|x| x.removed == 0).chain([&t]).filter(|x| !to.iter().any(|y| y.source == x.source)).cloned().collect();
        for y in &to {
            if t.source == y.source || others.iter().any(|x| x.removed == 0 && x.source == y.source) {
                continue;
            }
            let known = others.iter().any(|x| x.source == y.source) || self.own_titles(&y.source).await?.iter().any(|x| Key::of(x).same_season(&key));
            match go.pop_if(|_| !known) {
                // Moving keeps its address and whatever else was written on its page.
                Some(mut x) => {
                    let from = named(&x.source);
                    x.source = y.source.clone();
                    x.by_hand.retain(|h| !filed(h));
                    x.updates.retain(|k, _| !filed(k));
                    x.file(y.year);
                    self.learn_options(&x.values()).await?;
                    self.write_title(&x).await?;
                    self.record(&by.name, &format!("Moved “{name}” from {from} to {}", y.name)).await;
                }
                None => self.bridge(by, id, y).await?,
            }
        }
        let t = self.own_title(id).await?;
        let rows: Vec<Title> = self.siblings(&t).await?.into_iter().filter(|x| x.removed == 0).chain([t]).collect();
        if let Some(y) = to.iter().find(|y| !rows.iter().any(|x| x.source == y.source)) {
            return Err(Fail::new(409, format!("{} already has another entry for this season of “{name}”. Remove that one first.", y.name)));
        }
        for x in go {
            self.mark_removed(&x.id, now()).await?;
            self.record(&by.name, &format!("Took “{name}” off {}. It's in the trash. ({})", named(&x.source), x.id)).await;
        }
        self.changed.notify_one();
        self.rows.lock().await.clear();
        let stays = |x: &&Title| to.iter().any(|y| y.source == x.source);
        Ok(rows.iter().filter(stays).find(|x| x.id == id).or(rows.iter().find(stays)).map_or(id.into(), |x| x.id.clone()))
    }

    // ---- Joining ----

    /// Makes these rows one title. They were just added together, so they already say the same.
    pub async fn join(&self, ids: &[&str]) -> Res<()> {
        let run = crypto::id();
        for id in ids {
            self.db().run("UPDATE titles SET run = ? WHERE id = ?", vals![&run, *id]).await?;
        }
        if let Some(t) = self.find_title(ids[0]).await? {
            self.save_title(&t).await?;
        }
        Ok(())
    }

    /// Joins shows that were put in two years by hand or in Notion. Where the rows disagree, the one
    /// changed most recently wins, and what it replaces is written to the activity list.
    pub async fn join_pairs(&self) -> Res<()> {
        let _only = self.editing.lock().await;
        let years = self.trackers().await?;
        let year = |t: &Title| years.iter().find(|y| y.source == t.source).map(|y| y.year);
        let mut all = self.all_titles().await?;
        all.retain(|t| t.is_show() && year(t).is_some());
        let groups = pairs(&all);
        if groups.is_empty() {
            return Ok(());
        }
        let edits = self.db().rows("SELECT title, edited FROM notion_pages", &[]).await?;
        let edits: HashMap<String, i64> = edits.iter().filter_map(|r| Some((text(r, "title"), text(r, "edited").parse::<jiff::Timestamp>().ok()?.as_second()))).collect();
        for g in groups {
            let mut rows: Vec<&Title> = g.iter().map(|i| &all[*i]).collect();
            // Newest first, and of equals the earlier year.
            rows.sort_by_key(|t| (std::cmp::Reverse(edits.get(&t.id).copied().unwrap_or(t.created)), year(t)));
            let mut best = rows[0].clone();
            best.run = rows.iter().map(|t| &t.run).find(|r| !r.is_empty()).cloned().unwrap_or_else(crypto::id);
            let mut listed: Vec<i64> = rows.iter().filter_map(|t| year(t)).collect();
            listed.sort_unstable();
            let listed = listed.iter().map(i64::to_string).collect::<Vec<_>>().join(" and ");
            let mut lost = vec![];
            for other in &rows[1..] {
                let from = year(other).map(|y| y.to_string()).unwrap_or_default();
                lost.extend(best.absorb(other).into_iter().map(|c| Change { from: from.clone(), ..c }));
                self.db().run("UPDATE titles SET run = ? WHERE id = ?", vals![&best.run, &other.id]).await?;
            }
            best.updates.retain(|k, _| !filed(k));
            self.save_title(&best).await?;
            let name = best.one("Title");
            self.record_changes(APP, &format!("Joined “{name}” in {listed}, so changing it in one changes it in both"), &lost).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(source: &str, title: &str, start: &str, end: &str) -> Title {
        let mut t = Title::new(source);
        let one = |v: &str| Content::One(v.into());
        for (k, v) in [("Title", one(title)), ("Season", one("S01")), ("Category", one("Television")), ("Quarter", one("Q4"))] {
            t.set(k, &v);
        }
        if !start.is_empty() {
            t.set("Air Dates", &Content::Range { start: start.into(), end: Some(end.into()) });
        }
        t
    }

    #[test]
    fn a_change_reaches_every_year_but_not_its_filing() {
        let mut a = show("26", "Bad Monkey", "2026-12-02", "2027-02-03");
        let mut b = show("27", "Bad Monkey", "2026-12-02", "2027-02-03");
        b.file(2027);
        assert_eq!((b.one("Quarter"), b.one("Year")), ("Q1".into(), "2026-2027".into()));
        a.set("Logline", &Content::One("New".into()));
        a.set("Quarter", &Content::One("TBD".into()));
        a.updates.insert("Quarter".into(), Content::One("Q3".into()));
        b.follow(&a, Some(2027));
        assert_eq!((b.one("Logline"), b.one("Quarter")), ("New".into(), "Q1".into()));
        assert!(b.updates.is_empty(), "how the other row is filed is not this one's business");
        a.set("Air Dates", &Content::Range { start: "2027-01-06".into(), end: Some("2027-03-01".into()) });
        b.follow(&a, Some(2027));
        assert_eq!(b.one("Year"), "2027", "filed again, because the dates moved");
        b.by_hand.push("Year".into());
        a.set("Air Dates", &Content::Range { start: "2026-12-30".into(), end: Some("2027-03-01".into()) });
        b.follow(&a, Some(2027));
        assert_eq!(b.one("Year"), "2027", "someone chose this");
        assert!(b.by_hand.contains(&"Year".to_string()));
    }

    #[test]
    fn only_sure_matches_are_joined() {
        let far = show("27", "Yearly", "2027-02-01", "2027-03-01");
        let all = [
            show("26", "Bad Monkey", "2026-12-02", "2027-02-03"),
            show("27", "bad monkey", "2026-12-01", "2027-02-02"),
            show("26", "Yearly", "2026-02-01", "2026-03-01"),
            far,
            show("26", "Twice", "2026-12-02", "2027-02-03"),
            show("27", "Twice", "2026-12-02", "2027-02-03"),
            show("27", "Twice", "2026-12-02", "2027-02-03"),
            show("26", "Someday", "", ""),
            show("27", "Someday", "2027-05-01", "2027-06-01"),
        ];
        assert_eq!(pairs(&all), [[0, 1]]);
        let mut joined = all[..2].to_vec();
        joined.iter_mut().for_each(|t| t.run = "r".into());
        assert!(pairs(&joined).is_empty(), "once is enough");
    }

    #[test]
    fn nothing_is_lost_without_a_word() {
        let (mut a, mut b) = (show("26", "X", "2026-12-02", "2027-02-03"), show("27", "X", "2026-12-01", "2027-02-02"));
        b.set("Logline", &Content::One("Only here".into()));
        b.cover = "https://a.test/1.jpg".into();
        b.set("Quarter", &Content::One("Q1".into()));
        let lost = a.absorb(&b);
        assert_eq!(lost, [Change::between("Air Dates", "2026-12-02 to 2027-02-03".into(), "2026-12-01 to 2027-02-02".into(), "")]);
        assert_eq!((a.one("Logline"), a.cover.as_str(), a.one("Quarter")), ("Only here".into(), "https://a.test/1.jpg", "Q4".into()));
    }

    #[test]
    fn removals_are_told_from_other_entries() {
        assert_eq!(removal("Removed “Show (2026)” from Tracker (ab-12)"), Some("ab-12"));
        assert_eq!(removal("Moved a row to the trash (ab12)"), Some("ab12"));
        assert_eq!(removal("Removed “Show” from the trash for good"), None);
        assert_eq!(removal("Added “Show” to Tracker (ab12)"), None);
    }

    #[test]
    fn movies_and_typing_mistakes_stay_in_one_place() {
        let mut m = show("26", "Film", "2026-12-28", "2027-01-04");
        assert_eq!(m.years(), Some(2026..=2027));
        m.set("Category", &Content::One("Movie".into()));
        assert_eq!(m.years(), Some(2026..=2026));
        assert_eq!(show("26", "X", "2026-01-01", "2126-01-01").years(), Some(2026..=2029));
    }
}
