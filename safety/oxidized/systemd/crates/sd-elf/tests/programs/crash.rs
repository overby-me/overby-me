use std::collections::BTreeMap;

trait Shape {
    fn area(&self, x: i32) -> i32;
}
struct Square<T>(T);
impl<T: Copy + Into<i64>> Shape for Square<T> {
    #[inline(never)]
    fn area(&self, x: i32) -> i32 {
        let p = std::hint::black_box(8 as *const i32);
        (unsafe { p.read_volatile() }) + x + self.0.into() as i32
    }
}
mod deep {
    #[inline(never)]
    pub fn call(f: &dyn Fn(i32) -> i32, n: i32) -> i32 {
        if n == 0 { f(3) } else { call(f, n - 1) + 1 }
    }
}

fn main() {
    let how = std::env::args().nth(1).unwrap_or_default();
    let shapes: Vec<Box<dyn Shape + Send + Sync>> =
        vec![Box::new(Square(3i32)), Box::new(Square(3u8))];
    let r = match how.as_str() {
        "panic" => {
            let v = vec![1, 2, 3];
            deep::call(&|x| v[x as usize + 10], 4)
        }
        "thread" => std::thread::Builder::new()
            .name("worker".into())
            .spawn(move || deep::call(&|x| shapes[1].area(x), 2))
            .unwrap()
            .join()
            .unwrap(),
        "map" => {
            let mut m = BTreeMap::new();
            for i in 0..100 {
                m.insert(i, i);
            }
            m.iter()
                .map(|(a, b)| if *a == 50 { shapes[0].area(*b) } else { 0 })
                .sum()
        }
        _ => deep::call(&|x| shapes[0].area(x), 4),
    };
    println!("{r}");
}
