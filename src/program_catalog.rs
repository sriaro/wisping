use std::{io, path::Path};

use crate::clean_run::ltr;
use crate::engine::programs::{self, Program};
use crate::engine::{data, fsx, sys};

pub struct Row {
    pub program: Program,
    pub can_open: bool,
    pub can_uninstall: bool,
    pub title: String,
    pub subtitle: String,
    pub amount: String,
    pub location: String,
    pub tint: usize,
    name: String,
    publisher: String,
}

#[derive(Default)]
pub struct Catalog {
    all: Vec<Row>,
    order: Vec<usize>,
    pub filter: String,
    sort: i32,
    pub loaded: bool,
}

impl Catalog {
    pub fn replace(&mut self, rows: Vec<Row>) {
        self.all = rows;
        self.order.clear();
        self.order.extend(0..self.all.len());
        self.reorder();
        self.loaded = true;
    }

    pub fn sort(&self) -> i32 { self.sort }

    pub fn set_sort(&mut self, sort: i32) {
        if self.sort != sort {
            self.sort = sort;
            self.reorder();
        }
    }

    pub fn row(&self, index: usize) -> Option<&Row> { self.all.get(index) }

    pub fn visible(&self) -> Vec<(usize, &Row)> {
        let filter = self.filter.to_lowercase();
        self.order.iter().filter_map(|&index| {
            let row = &self.all[index];
            (row.name.contains(&filter) || row.publisher.contains(&filter)).then_some((index, row))
        }).collect()
    }

    fn reorder(&mut self) {
        self.order.sort_unstable_by(|&left, &right| {
            let a = &self.all[left];
            let b = &self.all[right];
            match self.sort {
                1 => b.program.size.cmp(&a.program.size),
                2 => b.program.date.cmp(&a.program.date),
                _ => std::cmp::Ordering::Equal,
            }.then_with(|| a.name.cmp(&b.name)).then_with(|| left.cmp(&right))
        });
    }
}

pub fn rows(list: Vec<Program>) -> Vec<Row> {
    list.into_iter().map(|program| {
        let title = ltr(&program.name);
        let details = [program.publisher.as_str(), program.version.as_str()].into_iter()
            .filter(|part| !part.is_empty()).collect::<Vec<_>>().join("  ·  ");
        let subtitle = if details.is_empty() { "—".to_string() } else { ltr(&details) };
        let amount = if program.size > 0 { data::format_size(program.size) } else { String::new() };
        let hash = program.name.bytes().fold(7u32, |hash, byte| hash.wrapping_mul(31).wrapping_add(u32::from(byte)));
        Row {
            name: program.name.to_lowercase(), publisher: program.publisher.to_lowercase(),
            can_open: local_location(&program).is_some_and(|location| fsx::plain_dir(location) == Some(true)),
            can_uninstall: programs::startable(&program),
            title, subtitle, amount, location: ltr(&program.location), tint: (hash % 7) as usize, program,
        }
    }).collect()
}

fn local_location(program: &Program) -> Option<&Path> {
    let bytes = program.location.as_bytes();
    (bytes.len() > 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\')
        .then(|| Path::new(&program.location))
}

pub fn open(program: &Program) {
    if let Some(location) = local_location(program) && fsx::plain_dir(location) == Some(true) {
        sys::reveal(location, true);
    }
}

pub fn launch(program: &Program) -> io::Result<()> {
    programs::launch_uninstaller(program)?;
    data::log(&format!("uninstaller started {}", program.name));
    Ok(())
}
