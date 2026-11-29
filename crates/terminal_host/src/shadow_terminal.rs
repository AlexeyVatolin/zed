use crate::{WindowSize, protocol::COLOR_COUNT};
use alacritty_terminal::{
    event::{Event, EventListener, WindowSize as AlacrittyWindowSize},
    grid::Dimensions,
    index::{Column, Line},
    term::{Config, Term},
};
use std::{cell::RefCell, rc::Rc, time::Instant};
use vte::ansi::{
    ClearMode, Handler as _, NamedPrivateMode, PrivateMode, Processor, Rgb, StdSyncHandler,
};

#[derive(Clone)]
struct QueryListener(Rc<RefCell<Vec<Event>>>);

impl EventListener for QueryListener {
    fn send_event(&self, event: Event) {
        if matches!(
            event,
            Event::PtyWrite(_) | Event::TextAreaSizeRequest(_) | Event::ColorRequest(..)
        ) {
            self.0.borrow_mut().push(event);
        }
    }
}

pub(crate) struct ShadowTerminal {
    term: Term<QueryListener>,
    listener: QueryListener,
    parser: Processor<StdSyncHandler>,
    size: WindowSize,
    colors: Vec<[u8; 3]>,
}

impl ShadowTerminal {
    pub(crate) fn new(
        size: WindowSize,
        colors: Vec<[u8; 3]>,
        scrolling_history: usize,
        alternate_scroll: bool,
    ) -> Self {
        let listener = QueryListener(Rc::new(RefCell::new(Vec::new())));
        let config = Config {
            scrolling_history,
            kitty_keyboard: true,
            ..Default::default()
        };
        let mut term = Term::new(config, &size, listener.clone());
        if !alternate_scroll {
            term.unset_private_mode(PrivateMode::Named(NamedPrivateMode::AlternateScroll));
        }
        Self {
            term,
            listener,
            parser: Processor::new(),
            size,
            colors,
        }
    }

    pub(crate) fn process(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.parser.advance(&mut self.term, bytes);
        self.take_responses()
    }

    pub(crate) fn complete_sync_if_due(&mut self) -> Vec<u8> {
        if self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.parser.stop_sync(&mut self.term);
            return self.take_responses();
        }
        Vec::new()
    }

    pub(crate) fn resize(&mut self, size: WindowSize) {
        self.size = size;
        self.term.resize(size);
    }

    pub(crate) fn clear(&mut self) {
        self.term.clear_screen(ClearMode::Saved);
        let point = self.term.grid().cursor.point;
        let columns = self.term.columns();
        let lines = self.term.screen_lines();
        let grid = self.term.grid_mut();
        grid.reset_region(..point.line);
        let line = grid[point.line][..Column(columns)].to_vec();
        for (column, cell) in line.into_iter().enumerate() {
            grid[Line(0)][Column(column)] = cell;
        }
        grid.cursor.point.line = Line(0);
        if lines > 1 {
            grid.reset_region(Line(1)..);
        }
    }

    pub(crate) fn set_colors(&mut self, colors: Vec<[u8; 3]>) {
        self.colors = colors;
    }

    fn take_responses(&mut self) -> Vec<u8> {
        let mut replies = Vec::new();
        for event in self.listener.0.borrow_mut().drain(..) {
            let response = match event {
                Event::PtyWrite(response) => response,
                Event::TextAreaSizeRequest(format) => format(AlacrittyWindowSize {
                    num_lines: self.size.rows,
                    num_cols: self.size.cols,
                    cell_width: self.size.cell_width,
                    cell_height: self.size.cell_height,
                }),
                Event::ColorRequest(index, format) if index < COLOR_COUNT => {
                    let color = self.term.colors()[index].unwrap_or_else(|| {
                        let [r, g, b] = self.colors.get(index).copied().unwrap_or([0, 0, 0]);
                        Rgb { r, g, b }
                    });
                    format(color)
                }
                _ => continue,
            };
            replies.extend_from_slice(response.as_bytes());
        }
        replies
    }
}

impl Dimensions for WindowSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.rows.max(1))
    }

    fn columns(&self) -> usize {
        usize::from(self.cols.max(2))
    }
}
