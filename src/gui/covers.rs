//! Модель строк с обложками: картинка берётся из кэша, когда строку показывают, и в модели не хранится.

use crate::images::Images;
use slint::{Image, Model, ModelNotify, ModelTracker};
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::rc::{Rc, Weak};

/// Обложка строки: откуда и в какое поле.
pub(super) struct Cover<T> {
    pub url: String,
    pub px: u32,
    pub set: fn(&mut T, Image),
}

pub(super) struct CoverModel<T> {
    rows: Vec<(T, Vec<Cover<T>>)>,
    images: Images,
    /// Обложки в пути: строка и номер обложки в ней.
    asked: RefCell<HashSet<(usize, usize)>>,
    notify: ModelNotify,
    this: Weak<Self>,
}

/// Сколько строк длинного списка держат обложки.
const RECENT: usize = 160;

/// Строки с обложками в порядке показа.
#[derive(Default)]
pub(super) struct Recent(VecDeque<usize>);

impl Recent {
    /// Отметить показанную строку и назвать ту, у которой обложку пора убрать.
    pub fn touch(&mut self, row: usize) -> Option<usize> {
        self.0.retain(|&r| r != row);
        self.0.push_back(row);
        if self.0.len() > RECENT { self.0.pop_front() } else { None }
    }
}

/// Запрос обложки. Снятый с очереди забывается, и строка спросит её снова.
struct Asked<T> {
    model: Weak<CoverModel<T>>,
    at: (usize, usize),
}

impl<T> Drop for Asked<T> {
    fn drop(&mut self) {
        if let Some(m) = self.model.upgrade() {
            m.asked.borrow_mut().remove(&self.at);
        }
    }
}

impl<T: Clone + 'static> CoverModel<T> {
    pub fn new(images: &Images, rows: Vec<(T, Vec<Cover<T>>)>) -> Rc<CoverModel<T>> {
        Rc::new_cyclic(|this| CoverModel { rows, images: images.clone(), asked: Default::default(), notify: Default::default(), this: this.clone() })
    }

    fn ask(&self, at: (usize, usize), cover: &Cover<T>) -> Option<Image> {
        let image = self.images.cached(&cover.url, cover.px);
        if image.is_some() || !self.asked.borrow_mut().insert(at) {
            return image;
        }
        let asked = Asked { model: self.this.clone(), at };
        self.images.get_shown(&cover.url, cover.px, move |_| {
            let (model, row) = (asked.model.upgrade(), asked.at.0);
            drop(asked);
            if let Some(m) = model {
                m.notify.row_changed(row);
            }
        });
        None
    }
}

impl<T: Clone + 'static> Model for CoverModel<T> {
    type Data = T;

    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn row_data(&self, row: usize) -> Option<T> {
        let (data, covers) = self.rows.get(row)?;
        let mut data = data.clone();
        for (slot, cover) in covers.iter().enumerate() {
            if let Some(image) = self.ask((row, slot), cover) {
                (cover.set)(&mut data, image);
            }
        }
        Some(data)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
