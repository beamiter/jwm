use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use jwm::core::models::{ClientKey as RuntimeClientKey, ScrollingState};
use rand::RngExt;
use slotmap::{SecondaryMap, SlotMap, new_key_type};
use std::cell::RefCell;
use std::rc::Rc;

// ===================================================================
//  通用占位符结构体 (两种模式共用)
// ===================================================================

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ClientGeometry {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MonitorGeometry {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizeHints;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClientState {
    Normal,
    Minimized,
    Fullscreen,
}

pub type Window = u32;

// ===================================================================
//  模式 1: 旧结构 (Rc<RefCell> 链表)
// ===================================================================

#[derive(Debug)]
pub struct OldWMClient {
    pub win: Window,
    pub geometry: ClientGeometry,
    pub state: ClientState,
    pub next: Option<Rc<RefCell<OldWMClient>>>,
    pub mon: Option<Rc<RefCell<OldWMMonitor>>>,
}

#[derive(Debug)]
pub struct OldWMMonitor {
    pub num: i32,
    pub geometry: MonitorGeometry,
    pub clients: Option<Rc<RefCell<OldWMClient>>>,
    pub next: Option<Rc<RefCell<OldWMMonitor>>>,
}

pub struct OldWM {
    pub monitors: Option<Rc<RefCell<OldWMMonitor>>>,
}

impl Default for OldWM {
    fn default() -> Self {
        Self::new()
    }
}

impl OldWM {
    pub fn new() -> Self {
        Self { monitors: None }
    }

    /// 添加监视器
    pub fn add_monitor(&mut self, num: i32) {
        let new_monitor = Rc::new(RefCell::new(OldWMMonitor {
            num,
            geometry: Default::default(),
            clients: None,
            next: self.monitors.clone(),
        }));
        self.monitors = Some(new_monitor);
    }

    /// 添加客户端到指定监视器
    pub fn add_client(&mut self, win: Window, monitor_num: i32) -> bool {
        if let Some(monitor) = self.find_monitor(monitor_num) {
            let new_client = Rc::new(RefCell::new(OldWMClient {
                win,
                geometry: ClientGeometry {
                    w: win,
                    ..Default::default()
                },
                state: ClientState::Normal,
                next: monitor.borrow().clients.clone(),
                mon: Some(Rc::clone(&monitor)),
            }));
            monitor.borrow_mut().clients = Some(new_client);
            true
        } else {
            false
        }
    }

    /// 查找监视器
    pub fn find_monitor(&self, num: i32) -> Option<Rc<RefCell<OldWMMonitor>>> {
        let mut current = self.monitors.clone();
        while let Some(mon) = current {
            if mon.borrow().num == num {
                return Some(mon);
            }
            current = mon.borrow().next.clone();
        }
        None
    }

    /// 查找客户端
    pub fn find_client(&self, win: Window) -> Option<Rc<RefCell<OldWMClient>>> {
        let mut current_mon = self.monitors.clone();
        while let Some(mon) = current_mon {
            let mut current_client = mon.borrow().clients.clone();
            while let Some(client) = current_client {
                if client.borrow().win == win {
                    return Some(client);
                }
                current_client = client.borrow().next.clone();
            }
            current_mon = mon.borrow().next.clone();
        }
        None
    }

    /// 删除客户端
    pub fn remove_client(&mut self, win: Window) -> bool {
        let mut current_mon = self.monitors.clone();
        while let Some(mon) = current_mon {
            let mut prev_client: Option<Rc<RefCell<OldWMClient>>> = None;
            let mut current_client = mon.borrow().clients.clone();

            while let Some(client) = current_client {
                if client.borrow().win == win {
                    let next = client.borrow().next.clone();
                    if let Some(prev) = prev_client {
                        prev.borrow_mut().next = next;
                    } else {
                        mon.borrow_mut().clients = next;
                    }
                    return true;
                }
                prev_client = Some(Rc::clone(&client));
                current_client = client.borrow().next.clone();
            }
            current_mon = mon.borrow().next.clone();
        }
        false
    }

    /// 更新客户端几何信息
    pub fn update_client_geometry(&mut self, win: Window, geometry: ClientGeometry) -> bool {
        if let Some(client) = self.find_client(win) {
            client.borrow_mut().geometry = geometry;
            true
        } else {
            false
        }
    }

    /// 交换相邻的两个客户端的几何信息
    pub fn swap_adjacent_clients(&mut self, win1: Window, win2: Window) -> bool {
        if let (Some(client1), Some(client2)) = (self.find_client(win1), self.find_client(win2)) {
            let geom1 = client1.borrow().geometry;
            let geom2 = client2.borrow().geometry;
            client1.borrow_mut().geometry = geom2;
            client2.borrow_mut().geometry = geom1;
            true
        } else {
            false
        }
    }

    /// 遍历所有客户端
    pub fn traverse_all_clients(&self) -> u64 {
        let mut total_width = 0u64;
        let mut current_mon = self.monitors.clone();

        while let Some(mon) = current_mon {
            let mut current_client = mon.borrow().clients.clone();
            while let Some(client) = current_client {
                total_width += client.borrow().geometry.w as u64;
                current_client = client.borrow().next.clone();
            }
            current_mon = mon.borrow().next.clone();
        }
        total_width
    }
}

// ===================================================================
//  模式 2: 新结构 (SlotMap + Keys)
// ===================================================================

new_key_type! {
    pub struct ClientKey;
    pub struct MonitorKey;
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewWMClient {
    pub win: Window,
    pub geometry: ClientGeometry,
    pub state: ClientState,
    pub mon: Option<MonitorKey>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewWMMonitor {
    pub num: i32,
    pub geometry: MonitorGeometry,
    pub sel: Option<ClientKey>,
}

pub struct NewWM {
    pub clients: SlotMap<ClientKey, NewWMClient>,
    pub monitors: SlotMap<MonitorKey, NewWMMonitor>,
    pub monitor_order: Vec<MonitorKey>,
    pub monitor_clients: SecondaryMap<MonitorKey, Vec<ClientKey>>,
    // 添加反向查找映射
    pub client_to_key: std::collections::HashMap<Window, ClientKey>,
    pub monitor_num_to_key: std::collections::HashMap<i32, MonitorKey>,
}

impl Default for NewWM {
    fn default() -> Self {
        Self::new()
    }
}

impl NewWM {
    pub fn new() -> Self {
        Self {
            clients: SlotMap::with_key(),
            monitors: SlotMap::with_key(),
            monitor_order: Vec::new(),
            monitor_clients: SecondaryMap::new(),
            client_to_key: std::collections::HashMap::new(),
            monitor_num_to_key: std::collections::HashMap::new(),
        }
    }

    /// 添加监视器
    pub fn add_monitor(&mut self, num: i32) -> MonitorKey {
        let monitor = NewWMMonitor {
            num,
            geometry: Default::default(),
            sel: None,
        };
        let key = self.monitors.insert(monitor);
        self.monitor_order.push(key);
        self.monitor_clients.insert(key, Vec::new());
        self.monitor_num_to_key.insert(num, key);
        key
    }

    /// 添加客户端到指定监视器
    pub fn add_client(&mut self, win: Window, monitor_num: i32) -> Option<ClientKey> {
        if let Some(&monitor_key) = self.monitor_num_to_key.get(&monitor_num) {
            let client = NewWMClient {
                win,
                geometry: ClientGeometry {
                    w: win,
                    ..Default::default()
                },
                state: ClientState::Normal,
                mon: Some(monitor_key),
            };
            let client_key = self.clients.insert(client);
            self.monitor_clients[monitor_key].push(client_key);
            self.client_to_key.insert(win, client_key);
            Some(client_key)
        } else {
            None
        }
    }

    /// 查找客户端
    pub fn find_client(&self, win: Window) -> Option<&NewWMClient> {
        self.client_to_key
            .get(&win)
            .and_then(|&key| self.clients.get(key))
    }

    /// 删除客户端
    pub fn remove_client(&mut self, win: Window) -> bool {
        if let Some(client_key) = self.client_to_key.remove(&win)
            && let Some(client) = self.clients.remove(client_key)
        {
            // 从监视器的客户端列表中移除
            if let Some(monitor_key) = client.mon
                && let Some(client_list) = self.monitor_clients.get_mut(monitor_key)
            {
                client_list.retain(|&key| key != client_key);
            }
            return true;
        }
        false
    }

    /// 更新客户端几何信息
    pub fn update_client_geometry(&mut self, win: Window, geometry: ClientGeometry) -> bool {
        if let Some(&client_key) = self.client_to_key.get(&win)
            && let Some(client) = self.clients.get_mut(client_key)
        {
            client.geometry = geometry;
            return true;
        }
        false
    }

    /// 交换相邻的两个客户端的几何信息
    /// 修复借用检查器问题的方法
    pub fn swap_adjacent_clients(&mut self, win1: Window, win2: Window) -> bool {
        // 方法1: 先获取key，然后检查它们是否有效
        let key1 = self.client_to_key.get(&win1).copied();
        let key2 = self.client_to_key.get(&win2).copied();

        match (key1, key2) {
            (Some(k1), Some(k2)) if k1 != k2 => {
                // 先读取两个几何信息
                let geom1 = self.clients.get(k1).unwrap().geometry;
                let geom2 = self.clients.get(k2).unwrap().geometry;

                // 然后分别更新
                if let Some(client1) = self.clients.get_mut(k1) {
                    client1.geometry = geom2;
                }
                if let Some(client2) = self.clients.get_mut(k2) {
                    client2.geometry = geom1;
                }
                true
            }
            _ => false,
        }
    }

    /// 替代的交换实现，使用更安全的方式
    pub fn swap_adjacent_clients_safe(&mut self, win1: Window, win2: Window) -> bool {
        if let (Some(&key1), Some(&key2)) =
            (self.client_to_key.get(&win1), self.client_to_key.get(&win2))
        {
            if key1 == key2 {
                return false; // 不能交换自己
            }

            // 使用 SlotMap 的安全接口
            if self.clients.contains_key(key1) && self.clients.contains_key(key2) {
                // 临时存储第一个客户端的几何信息
                let temp_geom = self.clients[key1].geometry;

                // 将第二个客户端的几何信息复制到第一个
                self.clients[key1].geometry = self.clients[key2].geometry;

                // 将临时存储的几何信息设置到第二个客户端
                self.clients[key2].geometry = temp_geom;

                return true;
            }
        }
        false
    }

    /// 遍历所有客户端
    pub fn traverse_all_clients(&self) -> u64 {
        let mut total_width = 0u64;
        for &monitor_key in &self.monitor_order {
            if let Some(client_keys) = self.monitor_clients.get(monitor_key) {
                for &client_key in client_keys {
                    total_width += self.clients[client_key].geometry.w as u64;
                }
            }
        }
        total_width
    }
}

// ===================================================================
//  基准测试函数
// ===================================================================

/// 设置旧模式测试数据
pub fn setup_old_wm(num_monitors: usize, num_clients: usize) -> OldWM {
    let mut wm = OldWM::new();
    let mut rng = rand::rng();

    // 添加监视器
    for i in 0..num_monitors {
        wm.add_monitor(i as i32);
    }

    // 添加客户端
    for i in 0..num_clients {
        let monitor_num = rng.random_range(0..num_monitors) as i32;
        wm.add_client(i as u32, monitor_num);
    }

    wm
}

/// 设置新模式测试数据
pub fn setup_new_wm(num_monitors: usize, num_clients: usize) -> NewWM {
    let mut wm = NewWM::new();
    let mut rng = rand::rng();

    // 添加监视器
    for i in 0..num_monitors {
        wm.add_monitor(i as i32);
    }

    // 添加客户端
    for i in 0..num_clients {
        let monitor_num = rng.random_range(0..num_monitors) as i32;
        wm.add_client(i as u32, monitor_num);
    }

    wm
}

// ===================================================================
//  基准测试配置
// ===================================================================

const CONFIGS: &[(usize, usize)] = &[
    (5, 100), // 小规模
              // (10, 1000), // 中规模
              // (20, 5000), // 大规模
];

fn benchmark_traversal(c: &mut Criterion) {
    let mut group = c.benchmark_group("Client Traversal");

    for &(num_monitors, num_clients) in CONFIGS {
        let config_name = format!("{}mon_{}cli", num_monitors, num_clients);

        // 旧模式
        let old_wm = setup_old_wm(num_monitors, num_clients);
        group.bench_with_input(
            BenchmarkId::new("Old_WM", &config_name),
            &old_wm,
            |b, wm| b.iter(|| wm.traverse_all_clients()),
        );

        // 新模式
        let new_wm = setup_new_wm(num_monitors, num_clients);
        group.bench_with_input(
            BenchmarkId::new("New_WM", &config_name),
            &new_wm,
            |b, wm| b.iter(|| wm.traverse_all_clients()),
        );
    }

    group.finish();
}

fn benchmark_add_clients(c: &mut Criterion) {
    let mut group = c.benchmark_group("Add Clients");

    for &(num_monitors, _) in CONFIGS {
        let config_name = format!("{}monitors", num_monitors);

        // 旧模式 - 添加客户端
        group.bench_with_input(
            BenchmarkId::new("Old_WM", &config_name),
            &num_monitors,
            |b, &num_mon| {
                b.iter_with_setup(
                    || {
                        let mut wm = OldWM::new();
                        for i in 0..num_mon {
                            wm.add_monitor(i as i32);
                        }
                        wm
                    },
                    |mut wm| {
                        let mut rng = rand::rng();
                        for i in 0..100 {
                            let monitor_num = rng.random_range(0..num_mon) as i32;
                            wm.add_client(i as u32, monitor_num);
                        }
                    },
                )
            },
        );

        // 新模式 - 添加客户端
        group.bench_with_input(
            BenchmarkId::new("New_WM", &config_name),
            &num_monitors,
            |b, &num_mon| {
                b.iter_with_setup(
                    || {
                        let mut wm = NewWM::new();
                        for i in 0..num_mon {
                            wm.add_monitor(i as i32);
                        }
                        wm
                    },
                    |mut wm| {
                        let mut rng = rand::rng();
                        for i in 0..100 {
                            let monitor_num = rng.random_range(0..num_mon) as i32;
                            wm.add_client(i as u32, monitor_num);
                        }
                    },
                )
            },
        );
    }

    group.finish();
}

fn benchmark_find_clients(c: &mut Criterion) {
    let mut group = c.benchmark_group("Find Clients");

    for &(num_monitors, num_clients) in CONFIGS {
        let config_name = format!("{}mon_{}cli", num_monitors, num_clients);

        // 旧模式 - 查找客户端
        let old_wm = setup_old_wm(num_monitors, num_clients);
        group.bench_with_input(
            BenchmarkId::new("Old_WM", &config_name),
            &old_wm,
            |b, wm| {
                let mut rng = rand::rng();
                b.iter(|| {
                    let win = rng.random_range(0..num_clients) as u32;
                    wm.find_client(win)
                })
            },
        );

        // 新模式 - 查找客户端
        let new_wm = setup_new_wm(num_monitors, num_clients);
        group.bench_with_input(
            BenchmarkId::new("New_WM", &config_name),
            &new_wm,
            |b, wm| {
                let mut rng = rand::rng();
                b.iter(|| {
                    let win = rng.random_range(0..num_clients) as u32;
                    wm.find_client(win)
                })
            },
        );
    }

    group.finish();
}

fn benchmark_remove_clients(c: &mut Criterion) {
    let mut group = c.benchmark_group("Remove Clients");

    for &(num_monitors, num_clients) in CONFIGS {
        let config_name = format!("{}mon_{}cli", num_monitors, num_clients);

        // 旧模式 - 删除客户端
        group.bench_with_input(
            BenchmarkId::new("Old_WM", &config_name),
            &(num_monitors, num_clients),
            |b, &(num_mon, num_cli)| {
                b.iter_with_setup(
                    || setup_old_wm(num_mon, num_cli),
                    |mut wm| {
                        let mut rng = rand::rng();
                        for _ in 0..10 {
                            let win = rng.random_range(0..num_cli) as u32;
                            wm.remove_client(win);
                        }
                    },
                )
            },
        );

        // 新模式 - 删除客户端
        group.bench_with_input(
            BenchmarkId::new("New_WM", &config_name),
            &(num_monitors, num_clients),
            |b, &(num_mon, num_cli)| {
                b.iter_with_setup(
                    || setup_new_wm(num_mon, num_cli),
                    |mut wm| {
                        let mut rng = rand::rng();
                        for _ in 0..10 {
                            let win = rng.random_range(0..num_cli) as u32;
                            wm.remove_client(win);
                        }
                    },
                )
            },
        );
    }

    group.finish();
}

fn benchmark_update_clients(c: &mut Criterion) {
    let mut group = c.benchmark_group("Update Clients");

    for &(num_monitors, num_clients) in CONFIGS {
        let config_name = format!("{}mon_{}cli", num_monitors, num_clients);

        // 旧模式 - 更新客户端
        group.bench_with_input(
            BenchmarkId::new("Old_WM", &config_name),
            &(num_monitors, num_clients),
            |b, &(num_mon, num_cli)| {
                b.iter_with_setup(
                    || setup_old_wm(num_mon, num_cli),
                    |mut wm| {
                        let mut rng = rand::rng();
                        let win = rng.random_range(0..num_cli) as u32;
                        let geom = ClientGeometry {
                            x: rng.random_range(0..1920),
                            y: rng.random_range(0..1080),
                            w: rng.random_range(100..800),
                            h: rng.random_range(100..600),
                        };
                        wm.update_client_geometry(win, geom);
                    },
                )
            },
        );

        // 新模式 - 更新客户端
        group.bench_with_input(
            BenchmarkId::new("New_WM", &config_name),
            &(num_monitors, num_clients),
            |b, &(num_mon, num_cli)| {
                b.iter_with_setup(
                    || setup_new_wm(num_mon, num_cli),
                    |mut wm| {
                        let mut rng = rand::rng();
                        let win = rng.random_range(0..num_cli) as u32;
                        let geom = ClientGeometry {
                            x: rng.random_range(0..1920),
                            y: rng.random_range(0..1080),
                            w: rng.random_range(100..800),
                            h: rng.random_range(100..600),
                        };
                        wm.update_client_geometry(win, geom);
                    },
                )
            },
        );
    }

    group.finish();
}

fn benchmark_swap_clients(c: &mut Criterion) {
    let mut group = c.benchmark_group("Swap Adjacent Clients");

    for &(num_monitors, num_clients) in &CONFIGS[..CONFIGS.len()] {
        // 只测试前两个配置
        let config_name = format!("{}mon_{}cli", num_monitors, num_clients);

        // 旧模式 - 交换客户端
        group.bench_with_input(
            BenchmarkId::new("Old_WM", &config_name),
            &(num_monitors, num_clients),
            |b, &(num_mon, num_cli)| {
                b.iter_with_setup(
                    || setup_old_wm(num_mon, num_cli),
                    |mut wm| {
                        let mut rng = rand::rng();
                        let win1 = rng.random_range(0..num_cli) as u32;
                        let win2 = rng.random_range(0..num_cli) as u32;
                        wm.swap_adjacent_clients(win1, win2);
                    },
                )
            },
        );

        // 新模式 - 交换客户端
        group.bench_with_input(
            BenchmarkId::new("New_WM", &config_name),
            &(num_monitors, num_clients),
            |b, &(num_mon, num_cli)| {
                b.iter_with_setup(
                    || setup_new_wm(num_mon, num_cli),
                    |mut wm| {
                        let mut rng = rand::rng();
                        let win1 = rng.random_range(0..num_cli) as u32;
                        let win2 = rng.random_range(0..num_cli) as u32;
                        wm.swap_adjacent_clients_safe(win1, win2);
                    },
                )
            },
        );
    }

    group.finish();
}

fn setup_scrolling_state(column_count: usize) -> ScrollingState {
    let mut keys: SlotMap<RuntimeClientKey, ()> = SlotMap::with_key();
    let mut state = ScrollingState::new();

    for _ in 0..column_count {
        let key = keys.insert(());
        state.columns.push(vec![key]);
        state.column_width_factors.push(1.0);
        state.focused_clients.push(Some(key));
    }
    state.focused_column = Some(column_count / 2);
    state
}

fn benchmark_scrolling_state_steady_sync(c: &mut Criterion) {
    let mut group = c.benchmark_group("Scrolling State Steady Sync");

    for column_count in [16, 256] {
        let mut state = setup_scrolling_state(column_count);
        let keys: Vec<_> = state.columns.iter().flatten().copied().collect();
        group.bench_function(BenchmarkId::new("sync_visible", column_count), |b| {
            b.iter(|| {
                state.sync_visible_clients(std::hint::black_box(&keys).iter().copied(), |_| None);
                std::hint::black_box(&state);
            });
        });
        group.bench_function(BenchmarkId::new("overview_strip", column_count), |b| {
            b.iter(|| state.overview_strip_geometry(std::hint::black_box(&keys)));
        });
        group.bench_function(BenchmarkId::new("retain_no_empty", column_count), |b| {
            b.iter(|| {
                state.retain_non_empty_columns();
                std::hint::black_box(&state);
            });
        });
    }

    group.finish();
}

fn benchmark_session_restore(c: &mut Criterion) {
    use jwm::jwm::session::{
        SessionWindowIdentity, migrate_session_json, plan_order_restore, plan_restore,
    };
    use std::hint::black_box;

    // Many terminals share a class. Measure both distinguishable and
    // ambiguous instances, with the current order reversed since capture.
    let mut group = c.benchmark_group("Session restore");
    for count in [8, 32, 128, 512, 2048] {
        let clients = (0..count).map(|i| {
            serde_json::json!({"class":"Terminal", "instance":format!("shell-{i}"), "tags":1})
        }).collect::<Vec<_>>();
        let json = serde_json::json!({"version": 1, "clients":clients}).to_string();
        let mut snapshot = migrate_session_json(&json).unwrap();
        let mut keys: SlotMap<RuntimeClientKey, ()> = SlotMap::with_key();
        let current: Vec<_> = snapshot
            .clients
            .iter()
            .rev()
            .map(|entry| {
                (
                    keys.insert(()),
                    SessionWindowIdentity {
                        class: "terminal".into(),
                        instance: entry.instance.clone(),
                    },
                )
            })
            .collect();
        let saved: Vec<_> = current.iter().rev().map(|(_, id)| id.clone()).collect();
        group.bench_function(BenchmarkId::new("order", count), |b| {
            b.iter(|| plan_order_restore(black_box(&saved), black_box(&current)));
        });
        for case in ["unique", "ambiguous"] {
            if case == "ambiguous" {
                for entry in &mut snapshot.clients {
                    entry.instance.clear();
                }
            }
            let live = || {
                current.iter().map(|(key, identity)| {
                    (*key, identity.class.as_str(), identity.instance.as_str())
                })
            };
            assert_eq!(
                plan_restore(&snapshot, live()).len(),
                if case == "unique" { current.len() } else { 0 }
            );
            group.bench_function(BenchmarkId::new(case, count), |b| {
                b.iter(|| plan_restore(black_box(&snapshot), black_box(live())));
            });
        }
    }
    group.finish();
}

fn benchmark_layouts(c: &mut Criterion) {
    use jwm::core::layout::{
        LayoutClient, LayoutParams, ScrollingParams, calculate_centered_master, calculate_grid,
        calculate_scrolling, calculate_three_col,
    };
    use jwm::core::types::Rect;
    use std::hint::black_box;

    let mut group = c.benchmark_group("Layout geometry");
    let params = LayoutParams {
        screen_area: Rect::new(-1920, 24, 1920, 1056),
        n_master: 1,
        m_fact: 0.55,
        gap: 8,
    };
    for count in [8, 32, 128] {
        let clients: Vec<_> = (0..count)
            .map(|key| LayoutClient {
                key,
                factor: 1.0 + (key % 3) as f32 * 0.25,
                border_w: 2,
            })
            .collect();
        let columns: Vec<_> = clients.chunks(4).map(<[_]>::to_vec).collect();
        let scrolling = ScrollingParams {
            screen_area: params.screen_area,
            column_width_ratio: 0.5,
            column_width_factors: vec![1.0; columns.len()],
            gap: params.gap,
            viewport_x: 0.0,
        };
        group.bench_function(BenchmarkId::new("grid", count), |b| {
            b.iter(|| calculate_grid(black_box(&params), black_box(&clients)));
        });
        group.bench_function(BenchmarkId::new("centered_master", count), |b| {
            b.iter(|| calculate_centered_master(black_box(&params), black_box(&clients)));
        });
        group.bench_function(BenchmarkId::new("three_col", count), |b| {
            b.iter(|| calculate_three_col(black_box(&params), black_box(&clients)));
        });
        group.bench_function(BenchmarkId::new("scrolling_last", count), |b| {
            b.iter(|| {
                calculate_scrolling(
                    black_box(&scrolling),
                    black_box(&columns),
                    columns.len() - 1,
                )
            });
        });
    }
    group.finish();
}

fn benchmark_damage(c: &mut Criterion) {
    #[cfg(feature = "x11-backends")]
    {
        use jwm::backend::x11::compositor::dirty_region::{DirtyRect, DirtyRegionTracker};
        use std::hint::black_box;

        let mut group = c.benchmark_group("X11 sparse damage");
        // Cover both sides of the 16-rectangle swap-with-damage budget.
        for count in [1, 8, 16, 17, 32] {
            let regions: Vec<_> = (0..count)
                .map(|i| DirtyRect::new(i % 8 * 230, i / 8 * 300, 10, 10))
                .collect();
            let mut tracker = DirtyRegionTracker::new(1920, 1080);
            group.bench_function(BenchmarkId::from_parameter(count), |b| {
                b.iter(|| {
                    tracker.clear();
                    for &rect in black_box(&regions) {
                        tracker.mark_dirty(rect);
                    }
                    black_box(tracker.merged());
                    black_box(tracker.iter().map(|rect| rect.area()).sum::<u64>())
                });
            });
        }
        group.finish();
    }
    #[cfg(not(feature = "x11-backends"))]
    let _ = c;
}

fn benchmark_wallpaper_selection(c: &mut Criterion) {
    use jwm::jwm::features::wallpaper::{EntryKind, select_wallpapers};
    use std::path::PathBuf;

    let mut group = c.benchmark_group("Wallpaper Selection");
    for count in [200, 40_000, 400_000] {
        group.bench_with_input(
            BenchmarkId::new("reverse_listing", count),
            &count,
            |b, &count| {
                b.iter(|| {
                    let entries = (0..count).rev().map(|index| {
                        (
                            PathBuf::from(format!("/images/{index:08}.png")),
                            EntryKind::File,
                        )
                    });
                    std::hint::black_box(select_wallpapers(entries, |_| unreachable!()));
                });
            },
        );
    }
    group.finish();
}

// Exercise the ranker in isolation, without desktop discovery, session
// snapshots or icon lookup. Use a permutation to avoid measuring a sort
// implementation's already-sorted fast path.
fn benchmark_launcher(c: &mut Criterion) {
    use jwm::jwm::features::launcher::{AppCandidate, parse_query, rank_rows};
    use std::hint::black_box;

    let mut group = c.benchmark_group("Launcher parsing");
    for (case, query) in [
        ("app", "terminal"),
        ("localized", "文本编辑器"),
        ("arithmetic", "(1.5e2 + .5) / 2"),
        ("ime", "＝（１２＋３）×２"),
        ("radix", "base: 0xFFFF_FFFF_FFFF_FFFF to dec"),
        ("radix_ime", "进制：２５５转十六进制"),
        ("units", "90 km/h to m/s"),
        ("mixed", "5 ft 10 in to cm"),
        ("unit_sum", "1h30min + 45min to min"),
        ("unit_difference_ime", "２公里－３５０米转米"),
        ("functions", "round(sqrt(3^2 + 4^2))"),
        ("function_units", "平方根（８１）米转厘米"),
        ("aggregates", "max(2^3, min(10, 6), -2)"),
        ("percentage", "15% off (200+40)"),
        ("percentage_ime", "调整（２４０，－１５）分钟转秒"),
        ("percentage_change", "change(80,100)"),
        ("data_rate", "100 Mbps to MiB/s"),
        ("transfer", "1 GiB at avg(80,120) Mbps to s"),
        ("transfer_ime", "８兆比特每秒持续１分３０秒转兆字节"),
        ("travel_time", "1 km 500 m at 5 m/s to min"),
        ("distance", "90 km/h for 1h30min to km"),
        ("speed_ime", "５公里用时２５分钟转公里／小时"),
        ("contrast", "contrast: #777 on #fff"),
        ("contrast_target", "contrast: #777 on #fff to AA"),
        ("clock", "time: 2026-07-14 5:30pm Beijing to Tokyo"),
        ("iso_week", "date: 2020-w53-5"),
        ("ordinal_date", "date: 2024-060"),
        ("ordinal_range", "日期：２０２４－３６６至２０２５－００１"),
        ("date_steps", "date: 2024-01-31 +1mo +1wd"),
        ("date_range", "日期：本周一到下周五减１个工作日"),
        ("month_end", "date: end of month 2024-02-14 +1wd"),
        ("weekdays", "date: weekdays start of month to end of month"),
        ("month_weekday", "date: last Fri of month 2024-02-14"),
        ("month_workday", "date: 3rd weekday of month 2024-06-15"),
        ("relative_period", "date: end of next month 2024-01-31"),
        ("specific_month", "date: last Fri of 2024-02"),
        ("specific_month_ime", "日期：２０２４年２月最后一个工作日"),
    ] {
        group.bench_function(case, |b| b.iter(|| parse_query(black_box(query))));
    }
    group.finish();

    let mut group = c.benchmark_group("Launcher ranking");
    let names: Vec<_> = (0..4096)
        .map(|i| format!("jwm app {:04}", i * 3583 % 4096))
        .collect();
    let aliases = ["editor".to_owned(), "文本编辑器".to_owned()];
    for localized in [false, true] {
        let apps: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| AppCandidate {
                search: name,
                aliases: if localized && i % 4 == 0 {
                    &aliases
                } else {
                    &[]
                },
                sort_key: name,
                desktop: i % 3 == 0,
                pin_order: None,
                usage: if i % 10 == 0 { (i % 50 + 1) as u32 } else { 0 },
            })
            .collect();
        let catalog = if localized { "mixed" } else { "plain" };
        for (case, query) in [
            ("empty", ""),
            ("prefix", "jwm"),
            ("sparse", "11"),
            ("reversed", "app jwm"),
            ("localized", "编辑 jwm"),
            ("scoped", "apps: is:desktop name:jwm -alias:editor 11"),
            ("miss", "no such app"),
        ] {
            let mode = parse_query(query);
            group.bench_function(BenchmarkId::new(case, catalog), |b| {
                b.iter(|| rank_rows(black_box(&mode), black_box(&apps), &[]));
            });
        }
    }
    group.finish();
}

// Each edit hits the same entries. Set up history and open the picker
// outside the timing loop to isolate row rebuilding from clipboard capture,
// image decoding and the initial inspection of each payload.
fn benchmark_clipboard(c: &mut Criterion) {
    use jwm::jwm::features::{
        ClipboardHistory, SystemUiState,
        clipboard::{MAX_ENTRIES, MAX_HISTORY_BYTES, MAX_IMAGE_HISTORY_BYTES},
    };
    use std::hint::black_box;

    let mut group = c.benchmark_group("Clipboard filtering");
    let mut measure_edits = |case: &str, history: &ClipboardHistory, query: &str| {
        let mut panel = SystemUiState::clipboard_picker(history);
        for ch in query.chars() {
            panel.push_clipboard_query(ch, history);
        }
        group.bench_function(case, |b| {
            b.iter(|| {
                panel.push_clipboard_query(black_box('p'), history);
                panel.pop_clipboard_query(history);
                black_box(&panel);
            });
        });
    };
    for (case, lines) in [("short", 1), ("multiline", 25_000), ("image", 0)] {
        let mut history = ClipboardHistory::new();
        if lines == 0 {
            // Only the encoded length and thumbnail key are needed for list rows.
            for i in 0..MAX_HISTORY_BYTES / MAX_IMAGE_HISTORY_BYTES {
                assert!(history.record_png(&vec![i as u8; MAX_IMAGE_HISTORY_BYTES], 0));
            }
        } else {
            let body = "ab 中文\n".repeat(lines);
            for i in 0..MAX_ENTRIES {
                assert!(history.record(&format!("project {i} {body}"), 0));
            }
        }
        measure_edits(case, &history, "");
    }
    // Each filter can inspect an entire unbroken line. Exercise repeated
    // edits after classification for accepted links and rejected one-liners.
    for (case, query) in [
        ("long links", "type:link "),
        ("single lines rejected", "is:multiline "),
        ("cached line count", "lines:>=3 "),
        ("cached word count", "words:1 "),
        ("Chinese query over ASCII links", "项目"),
    ] {
        let mut history = ClipboardHistory::new();
        let tail = "a".repeat(64 * 1024);
        for i in 0..MAX_ENTRIES {
            assert!(history.record(&format!("https://example.org/project/{i}/{tail}"), 0));
        }
        measure_edits(case, &history, query);
    }
    let mut history = ClipboardHistory::new();
    let tail = "x".repeat(64 * 1024);
    for i in 0..MAX_ENTRIES {
        assert!(history.record(&format!(r#"["project {i}","{tail}"]"#), 0));
    }
    measure_edits("cached JSON arrays", &history, "is:array ");
    group.finish();
}

fn benchmark_picker_filtering(c: &mut Criterion) {
    use jwm::jwm::features::{
        SystemUiState,
        media_library::{MediaCatalog, MediaEntry, MediaKind},
    };

    let catalog = MediaCatalog {
        kind: MediaKind::Music,
        message: String::new(),
        entries: (0..2000)
            .map(|i| MediaEntry {
                path: format!("/Music/Album {:03}/曲目 {i:04}.flac", i / 20),
                label: format!("曲目 {i:04}.flac"),
            })
            .collect(),
    };
    let mut group = c.benchmark_group("Picker filtering");
    for (case, query) in [
        ("all", "album"),
        ("narrow", "曲目 173"),
        ("miss", "missing"),
        ("multiple", "ALBUM 086 173"),
    ] {
        group.bench_function(case, |b| {
            b.iter_batched_ref(
                || SystemUiState::media_library(MediaKind::Music, Some(&catalog), false),
                |panel| {
                    for ch in query.chars() {
                        panel.push_char(std::hint::black_box(ch));
                    }
                    std::hint::black_box(&*panel);
                },
                criterion::BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

// 注册所有基准测试
criterion_group!(
    benches,
    benchmark_traversal,
    benchmark_add_clients,
    benchmark_find_clients,
    benchmark_remove_clients,
    benchmark_update_clients,
    benchmark_swap_clients,
    benchmark_scrolling_state_steady_sync,
    benchmark_session_restore,
    benchmark_layouts,
    benchmark_damage,
    benchmark_wallpaper_selection,
    benchmark_launcher,
    benchmark_clipboard,
    benchmark_picker_filtering
);
criterion_main!(benches);
