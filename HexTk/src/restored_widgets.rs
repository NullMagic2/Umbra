use crate::*;

fn child() -> OwnedWidget {
    let label = Label::new("body");
    label.widget().show().unwrap();
    OwnedWidget::new(label)
}

#[test]
fn frame_and_aspect_frame_keep_content_separate_from_caption() {
    let frame = Frame::new(Some("title")).unwrap();
    frame.set_child(FrameSlot::Content, Some(child())).unwrap();
    assert!(frame.child(FrameSlot::Label).is_some());
    assert!(frame.child(FrameSlot::Content).is_some());
    let policy = AspectFramePolicy::new(0.5, 0.5, 2.0, false).unwrap();
    let aspect = AspectFrame::new(None, policy).unwrap().frame();
    aspect.set_child(FrameSlot::Content, Some(child())).unwrap();
    let bounds = PixelRect::new(0, 0, 200, 200).unwrap();
    assert_eq!(
        aspect
            .compute_child_allocation(bounds)
            .unwrap()
            .aspect_ratio,
        Some(2.0)
    );
}

#[test]
fn grid_and_table_respect_spans() {
    let grid = Grid::new();
    let id = grid
        .attach_object(child(), GridAttachment::new(1, 2, 2, 1).unwrap())
        .unwrap();
    assert_eq!(grid.get_child_at(2, 2).unwrap().id, id);
    assert!(grid.get_child_at(3, 2).is_none());
    let table = Table::new(1, 1, false).unwrap();
    table.attach_defaults(child(), 0, 2, 0, 3).unwrap();
    assert_eq!(table.get_size(), (3, 2));
}

#[test]
fn fixed_children_can_move_to_a_scrolled_canvas() {
    let fixed = Fixed::new();
    let id = fixed.put(&child(), 20, 30).unwrap();
    fixed.move_child(id, 5, 6).unwrap();
    let canvas = LayoutCanvas::new(None, None).unwrap();
    canvas.set_size(500, 400).unwrap();
    canvas.put(&fixed.remove(id).unwrap(), 20, 30).unwrap();
    canvas
        .allocate_viewport(PixelRect::new(0, 0, 100, 100).unwrap())
        .unwrap();
    canvas.get_hadjustment().set_value(10.0).unwrap();
    assert_eq!(canvas.children_in_viewport()[0].x, 10.0);
}

#[test]
fn container_state_changes_without_a_backend() {
    let handle = HandleBox::new().unwrap();
    handle.add(&child()).unwrap();
    assert!(!handle.get_child_detached());
    let expander = Expander::new(Some("title")).unwrap();
    expander
        .set_child(ExpanderSlot::Content, Some(child()))
        .unwrap();
    expander.widget().show().unwrap();
    expander.activate().unwrap();
    assert!(expander.expanded());
    let reveal = Revealer::new();
    reveal.set_transition_duration(0).unwrap();
    reveal.set_child(Some(child())).unwrap();
    reveal.set_reveal_child(true).unwrap();
    assert!(reveal.child_revealed());
    let book = Notebook::new();
    book.append_page(&child(), NotebookTabLabel::Automatic)
        .unwrap();
    assert_eq!(book.n_pages(), 1);
}

#[test]
fn controls_keep_state() {
    let switch = Switch::new();
    switch.set_active(true).unwrap();
    assert!(switch.is_active());
    let bar = ProgressBar::new();
    bar.set_fraction(0.75).unwrap();
    assert_eq!(bar.fraction(), 0.75);
}

#[test]
fn mixer_applies_gain_and_channel_mute_without_hardware() {
    let card = AudioCard::new(AudioCardId::new(1), "test", vec![SoundMode::Stereo]).unwrap();
    let mut mixer = VirtualMixer::new(vec![card]).unwrap();
    assert!(matches!(
        mixer.render_interleaved(&[0.5, 0.5]),
        Err(MixerError::NoSelection)
    ));
    mixer
        .apply(AudioCommand::Select(AudioSelection {
            card: AudioCardId::new(1),
            mode: SoundMode::Stereo,
        }))
        .unwrap();
    mixer
        .apply(AudioCommand::SetGlobalVolume(Volume::new(0.5).unwrap()))
        .unwrap();
    mixer
        .apply(AudioCommand::SetChannelMuted {
            channel: ChannelPosition::FrontRight,
            muted: true,
        })
        .unwrap();
    assert_eq!(mixer.render_interleaved(&[0.5, 0.5]).unwrap(), [0.25, 0.0]);
    assert!(mixer.render_interleaved(&[0.5]).is_err());
}

#[test]
fn grid_draws_child_controls_in_the_print_dialog_layout() {
    use std::cell::Cell;
    use std::rc::Rc;

    let win = OffscreenWindow::new().unwrap();
    let grid = Grid::new();
    let queue = ComboBoxText::new().unwrap();
    queue.append_text("Office").unwrap();
    queue.set_active(Some(0)).unwrap();
    let drawn = Rc::new(Cell::new(false));
    let seen = drawn.clone();
    queue
        .widget()
        .connect_draw(move |_| {
            seen.set(true);
            false
        })
        .unwrap();
    grid.attach_object(
        OwnedWidget::new(queue),
        GridAttachment::new(1, 0, 1, 1).unwrap(),
    )
    .unwrap();
    let body = OwnedWidget::new(grid);
    body.show_all().unwrap();
    win.add_child(&body).unwrap();
    win.render_at_size(PixelDimensions::new(400, 160).unwrap())
        .unwrap();
    assert!(
        drawn.get(),
        "Grid skipped the queue selector during drawing"
    );
}

#[test]
fn button_and_combo_text_center_by_default_and_allow_overrides() {
    let button = Button::new("Print");
    assert_eq!(button.alignment(), (0.5, 0.5));
    button.set_alignment(0.0, 0.5).unwrap();
    assert_eq!(button.alignment(), (0.0, 0.5));

    let combo = ComboBoxText::new().unwrap();
    let cell = combo.combo_box().cell_layout().get_cells()[0].clone();
    assert_eq!(cell.get_alignment(), (0.5, 0.5));
    cell.set_alignment(1.0, 0.5).unwrap();
    combo.append_text("One-sided").unwrap();
    combo.set_active(Some(0)).unwrap();
    assert_eq!(cell.get_alignment(), (1.0, 0.5));
}

#[test]
fn nested_frame_paints_caption_gap_and_maps_replacement_content() {
    let win = OffscreenWindow::new().unwrap();
    let outer = Frame::new(Some("Outer")).unwrap();
    let card = Frame::new(Some("Card")).unwrap();
    // Offscreen windows have no screen theme. Supply a visible border so we
    // can distinguish both strokes from the transparent surface.
    let css = css::CssProvider::new();
    css.load_from_data("frame > border { border: 1px solid #777777; padding: 5px; }", 600)
        .unwrap();
    for frame in [&outer, &card] {
        frame.widget().get_style_context().unwrap().add_css_provider(&css, 600);
    }
    let first = child();
    card.set_content(Some(first.clone())).unwrap();
    outer.set_content(Some(OwnedWidget::new(card.clone()))).unwrap();
    let body = OwnedWidget::new(outer.clone());
    body.show_all().unwrap();
    win.add_child(&body).unwrap();
    let size = PixelDimensions::new(360, 180).unwrap();
    win.render_at_size(size).unwrap();
    assert!(first.widget_state().is_drawable());
    let image = win.get_pixbuf().unwrap().unwrap();
    for frame in [&outer, &card] {
        assert!(frame.widget().get_mapped());
        assert_eq!(frame.take_class_error(), None);
        let rect = frame.snapshot().allocation.unwrap().border_box;
        let x = (rect.x + rect.width / 2) as u32;
        let y = rect.y as u32;
        assert_ne!(image.surface().pixel(x, y), image.surface().pixel(x, y + 1));
    }
    let replacement = child();
    card.set_content(Some(replacement.clone())).unwrap();
    win.render_at_size(size).unwrap();
    assert!(!first.widget_state().get_mapped());
    assert!(replacement.widget_state().is_drawable());
    assert_eq!(card.take_class_error(), None);
}
