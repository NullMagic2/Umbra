use super::*;
use tk::combo_box::ComboBoxText;

/// Suppress notifications while rebuilding the list from application state.
#[derive(Clone)]
pub(super) struct Selector {
    pub combo: ComboBoxText,
    updating: Rc<Cell<bool>>,
}
impl Selector {
    pub fn new(row: &WidgetBox, width: i32) -> Result<Self> {
        let combo = ComboBoxText::new()?;
        combo.widget().set_size_request(width, 34);
        add(row, combo.clone(), true)?;
        Ok(Self {
            combo,
            updating: Default::default(),
        })
    }
    pub fn set(&self, items: &[String], selected: &str) -> Result {
        self.updating.set(true);
        let result = (|| {
            self.combo.remove_all();
            for item in items {
                self.combo.append_text(item)?;
            }
            let index = items.iter().position(|name| name == selected);
            if index.is_none() {
                self.combo.append_text(selected)?;
            }
            self.combo.set_active(Some(index.unwrap_or(items.len())))?;
            self.combo.widget().set_tooltip_text(Some(selected))?;
            Ok(())
        })();
        self.updating.set(false);
        result
    }
    pub fn set_efforts(&self, options: &crate::settings::ThinkingOptions, settings: &Settings) -> Result {
        let labels: Vec<_> = options.levels.iter().map(|e| e.label().to_owned()).collect();
        let current = options.selected(settings).map_or("Default", |e| e.label());
        self.set(&labels, current)?;
        self.combo.widget().set_sensitive(labels.len() > 1)?;
        Ok(())
    }

    pub fn index(&self) -> Result<usize> {
        self.combo
            .combo_box()
            .get_active()
            .map_err(|err| format!("Cannot read selection: {err:?}"))?
            .ok_or_else(|| "Choose an option.".into())
    }
    pub fn changed(&self, change: impl Fn(usize) + 'static) {
        let updating = self.updating.clone();
        self.combo.connect_changed(move |combo| {
            if !updating.get()
                && let Ok(Some(index)) = combo.get_active()
            {
                change(index)
            }
        });
    }
}
