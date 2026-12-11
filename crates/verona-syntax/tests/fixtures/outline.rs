// Fixture with siblings, nested definitions and duplicate names.
mod widgets {
    pub struct Panel {
        pub width: u16,
    }
    pub enum Mode {
        Active,
        Paused,
    }
    pub trait Draw {
        fn draw(&self);
    }
    impl Draw for Panel {
        fn draw(&self) {
            const MESSAGE: &str = "ready ☕";
            println!("{MESSAGE}");
        }
    }
}

fn main() {}
