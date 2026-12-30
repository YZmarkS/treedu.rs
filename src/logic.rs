use crate::{inode::*, layout::*, scanner::*, squarify::*};
use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::prelude::Rect;
use std::fs::{remove_dir_all, remove_file};
use std::path::PathBuf;
use std::rc::Rc;
use std::thread::JoinHandle;
use std::time::Duration;
use std::{cell::RefCell, sync::*, thread};
use SortBy::{ApparentSize, DiskUsage, ItemCount};

type CellIndex = usize;
type Deleted = bool;

#[derive(Clone)]
pub struct HistoryEntry {
    pub directory: Rc<RefCell<Inode>>,
    pub starting_index: usize,
    pub selected: CellIndex,
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum DeleteChoice {
    Yes,
    No,
}

#[derive(Debug)]
pub enum DeleteState {
    Confirmation {
        choice: DeleteChoice,
    },
    Start,
    InProgress {
        deleted_p: Arc<RwLock<std::io::Result<Deleted>>>,
        deleting_thread_handle: JoinHandle<()>,
    },
    Failed,
    Cleanup,
}

#[derive(Debug)]
pub enum State {
    Exit,
    Swapping,
    StartScanning,
    Scanning {
        base_inode_collected: Arc<RwLock<Option<Arc<Mutex<ScannerInode>>>>>,
        scanning_thread_handle: JoinHandle<()>,
    },
    ReturnToHeadOfCurrentDirectory,
    CalcNewLayout,
    DisplayTreemap {
        tiles: Vec<Tile>,
        neighbours: Vec<Neighbours>,
    },
    Delete {
        inode: Rc<RefCell<Inode>>,
        state: DeleteState,
    },
}

pub enum SortBy {
    ApparentSize,
    ItemCount,
    DiskUsage,
}

pub struct DrawAreas {
    pub directory_path_rect: Rect,
    pub entry_name_rect: Rect,
    pub entry_size_rect: Rect,
    pub canvas: Rect,
    pub help_rect: Rect,
    pub modal_rect: Rect,
}

pub struct Store {
    pub status: State,
    pub worker_pool_size: usize,

    pub root_path: PathBuf,
    pub root_inode: Rc<RefCell<Inode>>,
    pub history: Vec<HistoryEntry>,
    pub now: HistoryEntry,

    pub draw_areas: DrawAreas,
    pub sort_by: SortBy,
}

impl Store {
    pub fn delta(&mut self, status: State) -> State {
        use State::*;
        match status {
            /* Scanning

            The main challenge is communicating between the main rendering
            thread and the scanning threads. If the only goal is to notify
            completion, the interface does not need to be complicated. Channel,
            mutex are both sufficient.

            [StartScanning] status prepares the interface, spawns the scanning
            threads, and transition to [Scannig] state.

            [Scanning] status repeatedly check for completion. Once scanning is
            complete, convert scanning result and transition to cleanup status.
             */
            StartScanning => {
                let base_inode_collected = Arc::new(RwLock::new(None));
                let base_inode_collected_clone = base_inode_collected.clone();

                let worker_pool_size = self.worker_pool_size;
                let base_path = self.now.directory.borrow().path.clone();

                let scanning_thread_handle = thread::spawn(move || {
                    scan_base_path(worker_pool_size, base_path, base_inode_collected_clone);
                });

                Scanning {
                    base_inode_collected,
                    scanning_thread_handle,
                }
            }
            Scanning {
                base_inode_collected,
                scanning_thread_handle,
            } => {
                let maybe_base_inode_collected = base_inode_collected.read().unwrap().to_owned();

                if let Some(base_inode) = maybe_base_inode_collected {
                    scanning_thread_handle.join().unwrap();

                    let new_base_inode =
                        Rc::new(RefCell::new(Inode::try_from(base_inode).unwrap()));
                    self.now.directory.swap(&new_base_inode);

                    ReturnToHeadOfCurrentDirectory
                } else {
                    use crossterm::event::*;
                    let old_state = Scanning {
                        base_inode_collected,
                        scanning_thread_handle,
                    };
                    if let Ok(true) = poll(Duration::from_millis(20)) {
                        match read().unwrap() {
                            Event::Key(KeyEvent {
                                code: KeyCode::Char('q'),
                                kind: KeyEventKind::Press,
                                ..
                            }) => Exit,
                            _other => old_state,
                        }
                    } else {
                        old_state
                    }
                }
            }

            /* Manage History

            Refreshing directory and deleting files can cause inconsistency.
            Namely, consider we are viewing a directory with 10 elements, with
            the 10th being selected. After deleting the 10th element (whether by
            external forces or internally through app), the previously selected
            element becomes unavailable. Thus, it is crucial to recover from an
            inconsistent state after (re)scanning or file deletion.
             */
            ReturnToHeadOfCurrentDirectory => {
                let curr_directory = self.now.directory.clone();
                while self.history.last().is_some_and(|entry| {
                    entry.directory.borrow().path == curr_directory.borrow().path
                }) {
                    self.history.pop().unwrap();
                }

                self.now.selected = 0;
                self.now.starting_index = 0;

                CalcNewLayout
            }

            /* Getting terminal dimension for Layout Calculation

            We need to know the terminal size on startup and on window resize.
            While [crossterm] provides some interface for getting the terminal
            dimension, I want one source of truth, and is currently using the
             */
            CalcNewLayout => {
                let InodeDetail::Dir(children) = &(self.now.directory.borrow().detail) else {
                    panic!("CalcNewLayout: Current inode is not a directory");
                };

                let DrawAreas { canvas, .. } = self.draw_areas;

                let metric = | inode: &Rc<RefCell<Inode>> | -> SizeUnit {
		    let inode = inode.borrow();
		    match self.sort_by {
			ApparentSize => inode.apparent_size,
			ItemCount => inode.item_count,
			DiskUsage => inode.disk_usage,
		    }
		};

                let squarify = squarify(
                    &children[self.now.starting_index..],
		    &metric,
                    // The minus one is very annoying because of off-by-one unit
                    canvas.width - 1,
                    canvas.height - 1,
                );
                let rects = squarify_to_rects(&squarify, canvas);
                let tiles = make_tiles(&rects, children, self.now.starting_index);
                let neighbours = make_neighbours(&tiles);

                DisplayTreemap { tiles, neighbours }
            }

            /* Delete Selected

            Simple business logic, but many house keeping
             */
            Delete { inode, state } => self.delta_delete(inode, state),

            /* Displaying and Waiting for User Input

            If there are no computation to be done, then the application is
            waiting for some terminal event to happen.

            The code is ugly but necessary.
             */
            DisplayTreemap { tiles, neighbours } => {
                use crossterm::event::{
                    KeyCode::{Backspace, Char, Down, Enter, Esc, Left, Right, Up},
                    KeyEventKind::Press,
                };
                let event = crossterm::event::read().unwrap();
                match event {
                    Event::Resize(_, _) => CalcNewLayout,
                    /* Key Event Duplication

                    Known [crossterm] issue. The default key press event is [Press].
                    - Official documentation: https://docs.rs/crossterm/latest/crossterm/event/struct.KeyEvent.html#structfield.kind
                    - Double key input on Windows: https://github.com/crossterm-rs/crossterm/issues/772
                    - Proposal to make release event opt-in: https://github.com/crossterm-rs/crossterm/pull/778
                     */
                    Event::Key(KeyEvent {
                        code, kind: Press, ..
                    }) => match code {
                        Up => {
                            self.up(&neighbours);
                            DisplayTreemap { tiles, neighbours }
                        }
                        Down => {
                            self.down(&neighbours);
                            DisplayTreemap { tiles, neighbours }
                        }
                        Left => {
                            self.left(&neighbours);
                            DisplayTreemap { tiles, neighbours }
                        }
                        Right => {
                            self.right(&neighbours);
                            DisplayTreemap { tiles, neighbours }
                        }
                        Esc => {
                            self.go_out();
                            CalcNewLayout
                        }
                        Backspace => {
                            self.go_out();
                            CalcNewLayout
                        }
                        Enter => {
                            self.go_in(&tiles);
                            CalcNewLayout
                        }
			Char('c') => {
			    self.sort_by = match self.sort_by {
				ApparentSize => DiskUsage,
				DiskUsage => ItemCount,
				ItemCount => ApparentSize,
			    };
			    CalcNewLayout
			},
                        Char('r') => StartScanning,
                        Char('d') => match &(tiles[self.now.selected].data) {
                            TileData::Inode { inode } => Delete {
                                inode: inode.clone(),
                                state: DeleteState::Confirmation {
                                    choice: DeleteChoice::No,
                                },
                            },
                            _non_inode => DisplayTreemap { tiles, neighbours },
                        },
                        Char('q') => Exit,
                        _other_keys => DisplayTreemap { tiles, neighbours },
                    },
                    _non_key_event => DisplayTreemap { tiles, neighbours },
                }
            }

            /* Intermediate States

            The following states should only be used as a mean to transition to
            other states.
             */
            Exit => Exit,
            Swapping => {
                panic!(
                    "Swapping: Status should only be used as a placeholder during delta transition"
                )
            }
        }
    }

    /* Movement: Up, Down, Left, Right
     */
    pub fn up(&mut self, neighbours: &Vec<Neighbours>) {
        match neighbours[self.now.selected].top {
            None => (),
            Some(new_index) => self.now.selected = new_index,
        }
    }
    pub fn down(&mut self, neighbours: &Vec<Neighbours>) {
        match neighbours[self.now.selected].bottom {
            None => (),
            Some(new_index) => self.now.selected = new_index,
        }
    }
    pub fn left(&mut self, neighbours: &Vec<Neighbours>) {
        match neighbours[self.now.selected].left {
            None => (),
            Some(new_index) => self.now.selected = new_index,
        }
    }

    pub fn right(&mut self, neighbours: &Vec<Neighbours>) {
        match neighbours[self.now.selected].right {
            None => (),
            Some(new_index) => self.now.selected = new_index,
        }
    }

    /* Movement: Go in

    Attempts to go into the selected cell.

    There are 4 cases:
    1. The current cell represents a file. Then this is a no-op
    2. The current cell is a directory. Then we save the current state into
    history. [self.now] gets updated with new directory, [starting_index] and
    [selected] both get set to first element in the directory.
    3. The current cell represents "the tail" of the content in current directory.
    Push [self.now] into history stack as in case 2. [self.now] stays in the same
    directory, [starting_index] is updated, and [selected] resets to 0.
    4. The current cell represents nothing. The most likely case is when the
    current directory is empty. Regardless, this is a no-op.
     */
    pub fn go_in(&mut self, cells: &Vec<Tile>) {
        let cell = &cells[self.now.selected];

        match &cell.data {
            TileData::Inode { inode } => {
                let inode_rc = inode.clone();

                if let InodeDetail::Dir(_) = inode_rc.borrow().detail {
                    let now = self.now.clone();
                    let next = HistoryEntry {
                        directory: inode.clone(),
                        starting_index: 0,
                        selected: 0,
                    };
                    self.history.push(now);
                    self.now = next;
                }
            }
            TileData::Other { starting_index, .. } => {
                let now = self.now.clone();
                let next = HistoryEntry {
                    directory: self.now.directory.clone(),
                    starting_index: *starting_index,
                    selected: 0,
                };
                self.history.push(now);
                self.now = next;
            }
            TileData::Empty => {}
        }
    }

    /* Movement: Go out

    Attempt to get out one level

    Refreshing the directory or deleting a file can change the disk usage.
    We recomputing the total usage on exiting a directory to reflect the change.
    */
    pub fn go_out(&mut self) {
        if self.history.is_empty() {
            return;
        }

        self.now = self.history.pop().unwrap();

        let Inode {
            apparent_size: usage,
            detail: InodeDetail::Dir(children),
            ..
        } = &mut (*(self.now.directory.borrow_mut()))
        else {
            panic!("Go Out: Exited to a non directory inode")
        };
        *usage = children
            .iter()
            .map(|inode| inode.borrow().apparent_size)
            .sum();
        children.sort_by_key(|inode| inode.borrow().apparent_size);
        children.reverse();
    }

    fn delta_delete(&mut self, inode: Rc<RefCell<Inode>>, state: DeleteState) -> State {
        use DeleteState::*;
        use State::*;
        match state {
            Confirmation { choice } => {
                use crossterm::event::{
                    Event::Key,
                    KeyCode::{Enter, Left, Right},
                    KeyEventKind::Press,
                };
                use DeleteChoice::*;

                let event = crossterm::event::read().unwrap();
                match (event, choice) {
                    (
                        Key(KeyEvent {
                            code: Enter,
                            kind: Press,
                            ..
                        }),
                        Yes,
                    ) => Delete {
                        inode,
                        state: Start,
                    },
                    (
                        Key(KeyEvent {
                            code: Enter,
                            kind: Press,
                            ..
                        }),
                        No,
                    ) => CalcNewLayout,
                    (
                        Key(KeyEvent {
                            code: Left,
                            kind: Press,
                            ..
                        }),
                        _,
                    ) => Delete {
                        inode,
                        state: Confirmation { choice: Yes },
                    },
                    (
                        Key(KeyEvent {
                            code: Right,
                            kind: Press,
                            ..
                        }),
                        _,
                    ) => Delete {
                        inode,
                        state: Confirmation { choice: No },
                    },
                    (
                        Key(KeyEvent {
                            code: KeyCode::Char('q'),
                            kind: Press,
                            ..
                        }),
                        _,
                    ) => Exit,
                    (_, choice) => Delete {
                        inode,
                        state: Confirmation { choice },
                    },
                }
            }
            Start => {
                let index_in_directory = self.now.starting_index + self.now.selected;
                let current_directory = self.now.directory.borrow();
                let children = match &(current_directory.detail) {
                    InodeDetail::Dir(children) => children,
                    _ => panic!(
                        "delta_delete | DeleteSelected: Durrent \"directory\" is not a directory"
                    ),
                };
                let child = match children.get(index_in_directory) {
                    Some(child) => child,
                    None => panic!("delta_delete | DeleteSelected: Cannot find inode to delete"),
                };
                let path_to_delete = child.borrow().path.clone();

                let deleted_p = Arc::new(RwLock::new(Ok(false)));
                let deleted_p_clone = Arc::clone(&deleted_p);
                let deleting_thread_handle = match child.borrow().detail {
                    InodeDetail::Dir(_) => thread::spawn(move || {
                        let remove_result = remove_dir_all(path_to_delete);
                        let remove_result = remove_result.map(|_| true);
                        *deleted_p_clone.write().unwrap() = remove_result;
                    }),
                    InodeDetail::Reg | InodeDetail::Sym => thread::spawn(move || {
                        let remove_result = remove_file(path_to_delete);
                        let remove_result = remove_result.map(|_| true);
                        *deleted_p_clone.write().unwrap() = remove_result;
                    }),
                };

                Delete {
                    inode,
                    state: InProgress {
                        deleted_p,
                        deleting_thread_handle,
                    },
                }
            }
            InProgress {
                deleted_p,
                deleting_thread_handle,
            } => {
                let status_ref = deleted_p.read().unwrap();
                let status = match status_ref.as_ref() {
                    Ok(b) => Ok(b),
                    Err(_e) => Err(()),
                };

                match status {
                    Ok(false) => Delete {
                        inode,
                        state: InProgress {
                            deleted_p: deleted_p.clone(),
                            deleting_thread_handle,
                        },
                    },
                    Ok(true) => {
                        deleting_thread_handle.join().unwrap();
                        Delete {
                            inode,
                            state: Cleanup,
                        }
                    }
                    Err(()) => Delete {
                        inode,
                        state: Failed,
                    },
                }
            }
            Failed => {
                use crossterm::event::Event::Key;
                let event = crossterm::event::read().unwrap();
                match event {
                    Key(KeyEvent { .. }) => CalcNewLayout,
                    _ => Delete {
                        inode,
                        state: Failed,
                    },
                }
            }
            /* Clean up

            Remove the logical inode from memory.
            Modify the history to remain consistent.
             */
            Cleanup => {
                let index_in_directory = self.now.starting_index + self.now.selected;
                let Inode {
                    apparent_size: usage,
                    detail: InodeDetail::Dir(children),
                    ..
                } = &mut *self.now.directory.borrow_mut()
                else {
                    unreachable!(
                        "delta_delete | DeletionCleanup: Durrent \"directory\" is not a directory"
                    )
                };
                let children_count = children.len();
                children.remove(index_in_directory);
                if index_in_directory + 1 == children_count && 0 < self.now.selected {
                    self.now.selected -= 1;
                }

                *usage = children
                    .iter()
                    .map(|inode| inode.borrow().apparent_size)
                    .sum();

                /* TODO: Is modifying the history stack really necessary?

                Is the state still incoherent?
                If the state is still coherent, is it possible to enter an
                incoherent state?
                 */

                CalcNewLayout
            }
        }
    }
}
