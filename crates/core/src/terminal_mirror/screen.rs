//! Observe real VTE mode transitions without swapping or clearing the live grid.

use alacritty_terminal::{
    event::VoidListener,
    grid::Grid,
    term::{Term, TermMode, cell::Cell},
    vte::ansi::{
        Attr, CharsetIndex, ClearMode, CursorShape, CursorStyle, Handler, Hyperlink, KeyboardModes,
        KeyboardModesApplyBehavior, LineClearMode, Mode, NamedPrivateMode, PrivateMode, Rgb,
        StandardCharset, TabulationClearMode,
    },
};

pub(super) struct Screen<'a> {
    pub(super) term: &'a mut Term<VoidListener>,
    pub(super) primary: &'a mut Option<Grid<Cell>>,
}

// The Handler trait supplies no-op defaults, so forwarding each method that
// Term implements is important. Audit this list when upgrading Alacritty/VTE.
macro_rules! forward {
    ($($name:ident ($($arg:ident : $ty:ty),*);)*) => {
        $(fn $name(&mut self, $($arg: $ty),*) {
            Handler::$name(self.term, $($arg),*);
        })*
    };
}

impl Handler for Screen<'_> {
    fn set_private_mode(&mut self, mode: PrivateMode) {
        if mode == PrivateMode::Named(NamedPrivateMode::SwapScreenAndSetRestoreCursor)
            && !self.term.mode().contains(TermMode::ALT_SCREEN)
        {
            // ponytail: one extra grid while fullscreen; use an upstream
            // read-only inactive-grid accessor if the memory cost matters.
            let mut grid = self.term.grid().clone();
            grid.saved_cursor = grid.cursor.clone();
            *self.primary = Some(grid);
        }
        Handler::set_private_mode(self.term, mode);
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        Handler::unset_private_mode(self.term, mode);
        if !self.term.mode().contains(TermMode::ALT_SCREEN) {
            *self.primary = None;
        }
    }

    fn reset_state(&mut self) {
        Handler::reset_state(self.term);
        *self.primary = None;
    }

    forward! {
        input(c: char);
        decaln();
        goto(line: i32, col: usize);
        goto_line(line: i32);
        goto_col(col: usize);
        insert_blank(count: usize);
        move_up(lines: usize);
        move_down(lines: usize);
        move_forward(cols: usize);
        move_backward(cols: usize);
        identify_terminal(intermediate: Option<char>);
        report_keyboard_mode();
        push_keyboard_mode(mode: KeyboardModes);
        pop_keyboard_modes(to_pop: u16);
        set_keyboard_mode(mode: KeyboardModes, apply: KeyboardModesApplyBehavior);
        device_status(arg: usize);
        move_down_and_cr(lines: usize);
        move_up_and_cr(lines: usize);
        put_tab(count: u16);
        backspace();
        carriage_return();
        linefeed();
        bell();
        substitute();
        newline();
        set_horizontal_tabstop();
        scroll_up(lines: usize);
        scroll_down(lines: usize);
        insert_blank_lines(lines: usize);
        delete_lines(lines: usize);
        erase_chars(count: usize);
        delete_chars(count: usize);
        move_backward_tabs(count: u16);
        move_forward_tabs(count: u16);
        save_cursor_position();
        restore_cursor_position();
        clear_line(mode: LineClearMode);
        set_color(index: usize, color: Rgb);
        dynamic_color_sequence(prefix: String, index: usize, terminator: &str);
        reset_color(index: usize);
        clipboard_store(clipboard: u8, base64: &[u8]);
        clipboard_load(clipboard: u8, terminator: &str);
        clear_screen(mode: ClearMode);
        clear_tabs(mode: TabulationClearMode);
        reverse_index();
        set_hyperlink(hyperlink: Option<Hyperlink>);
        terminal_attribute(attr: Attr);
        report_private_mode(mode: PrivateMode);
        set_mode(mode: Mode);
        unset_mode(mode: Mode);
        report_mode(mode: Mode);
        set_scrolling_region(top: usize, bottom: Option<usize>);
        set_keypad_application_mode();
        unset_keypad_application_mode();
        configure_charset(index: CharsetIndex, charset: StandardCharset);
        set_active_charset(index: CharsetIndex);
        set_cursor_style(style: Option<CursorStyle>);
        set_cursor_shape(shape: CursorShape);
        set_title(title: Option<String>);
        push_title();
        pop_title();
        text_area_size_pixels();
        text_area_size_chars();
    }
}
