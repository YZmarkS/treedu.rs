use std::cell::RefCell;
use std::env;
use std::fs::symlink_metadata;
use std::rc::Rc;
use std::{io, path::Path};
use logic::SortBy::DiskUsage;
use ratatui::{layout::{Rect}};

mod inode;
mod layout;
mod logic;
mod main_loop;
mod render;
mod render_utils;
mod scanner;
mod squarify;
use inode::*;
use logic::*;
use scanner::get_disk_usage;

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let path = Path::new(args.get(1).unwrap()).canonicalize().unwrap();
    let metadata = symlink_metadata(&path).unwrap();

    if !metadata.is_dir() {
	panic!("{:?} is not a directory", path);
    }

    let worker_pool_size = 10;

    let root_inode: Rc<RefCell<Inode>> = Rc::new(RefCell::new(Inode {
        path: path.clone(),
        apparent_size: metadata.len() as SizeUnit,
	item_count: 0,
	disk_usage: get_disk_usage(&metadata),
        detail: InodeDetail::Dir(Vec::new()),
    }));

    let mut state = Store {
        status: State::StartScanning,
        worker_pool_size,
        root_path: path.clone(),

        root_inode: root_inode.clone(),
        history: Vec::new(),
        now: HistoryEntry {
            directory: root_inode.clone(),
            starting_index: 0,
            selected: 0,
        },

        draw_areas: DrawAreas {
            directory_path_rect: Rect::new(0, 0, 0, 0),
            entry_name_rect: Rect::new(0, 0, 0, 0),
            entry_size_rect: Rect::new(0, 0, 0, 0),
            canvas: Rect::new(0, 0, 0, 0),
            help_rect: Rect::new(0, 0, 0, 0),
            modal_rect: Rect::new(0, 0, 0, 0),
        },
	sort_by: DiskUsage,
    };

    ratatui::run(|terminal| state.main_loop(terminal)).unwrap();

    Ok(())
}
