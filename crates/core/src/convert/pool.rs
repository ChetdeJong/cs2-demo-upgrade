#![cfg(not(target_arch = "wasm32"))]

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

type TaskFn = Box<dyn FnOnce() + Send + 'static>;

struct PoolState {
	queue: Vec<TaskFn>,
	shutdown: bool,
}

/// Persistent fixed-size worker pool for bounded parallel batches without per-batch thread spawn.
pub(crate) struct WorkerPool {
	shared: Arc<(Mutex<PoolState>, Condvar)>,
	workers: Vec<JoinHandle<()>>,
}

impl WorkerPool {
	pub(crate) fn new(total_threads: usize) -> Self {
		// Caller participates as one thread, so spawn `total_threads - 1` background workers.
		let bg_workers = total_threads.saturating_sub(1);
		let shared = Arc::new((
			Mutex::new(PoolState {
				queue: Vec::new(),
				shutdown: false,
			}),
			Condvar::new(),
		));
		let mut workers = Vec::with_capacity(bg_workers);
		for _ in 0..bg_workers {
			let shared = Arc::clone(&shared);
			workers.push(thread::spawn(move || {
				let (lock, cvar) = &*shared;
				loop {
					let task = {
						let mut state = lock.lock().unwrap();
						while state.queue.is_empty() && !state.shutdown {
							state = cvar.wait(state).unwrap();
						}
						if state.shutdown && state.queue.is_empty() {
							return;
						}
						state.queue.pop()
					};
					if let Some(task) = task {
						task();
					}
				}
			}));
		}
		Self { shared, workers }
	}

	/// Runs `f(item)` over all `items` in parallel, returning results in the exact input order.
	pub(crate) fn map<T, R, F>(&self, mut items: Vec<T>, f: F) -> Vec<R>
	where
		T: Send + 'static,
		R: Send + 'static,
		F: Fn(T) -> R + Send + Sync + 'static,
	{
		let total = items.len();
		if total == 0 {
			return Vec::new();
		}
		let max_chunks = (self.workers.len() + 1).min(total);
		if max_chunks <= 1 {
			return items.into_iter().map(f).collect();
		}

		// Partition `items` into `max_chunks` balanced contiguous chunks; caller executes chunk 0.
		let base = total / max_chunks;
		let rem = total % max_chunks;
		let mut chunks: Vec<Vec<T>> = Vec::with_capacity(max_chunks);
		for i in (0..max_chunks).rev() {
			let len = base + usize::from(i < rem);
			let split_at = items.len() - len;
			chunks.push(items.split_off(split_at));
		}
		chunks.reverse();

		let mut chunk_iter = chunks.into_iter();
		let first_chunk = chunk_iter.next().unwrap();
		let bg_count = max_chunks - 1;

		let outputs: Arc<Mutex<Vec<Option<Vec<R>>>>> = Arc::new(Mutex::new((0..bg_count).map(|_| None).collect()));
		let panic_slot: Arc<Mutex<Option<Box<dyn std::any::Any + Send>>>> = Arc::new(Mutex::new(None));
		let done_cond = Arc::new((Mutex::new(0usize), Condvar::new()));
		let f = Arc::new(f);

		{
			let (lock, cvar) = &*self.shared;
			let mut state = lock.lock().unwrap();
			for (slot_idx, chunk) in chunk_iter.enumerate() {
				let outputs = Arc::clone(&outputs);
				let panic_slot = Arc::clone(&panic_slot);
				let done_cond = Arc::clone(&done_cond);
				let f = Arc::clone(&f);
				state.queue.push(Box::new(move || {
					let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
						chunk.into_iter().map(|it| f(it)).collect::<Vec<R>>()
					}));
					match res {
						Ok(vec) => outputs.lock().unwrap()[slot_idx] = Some(vec),
						Err(payload) => {
							let mut slot = panic_slot.lock().unwrap();
							if slot.is_none() {
								*slot = Some(payload);
							}
						}
					}
					let (dlock, dcvar) = &*done_cond;
					let mut done = dlock.lock().unwrap();
					*done += 1;
					if *done == bg_count {
						dcvar.notify_one();
					}
				}));
			}
			cvar.notify_all();
		}

		let mut all = Vec::with_capacity(total);
		let caller_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			for item in first_chunk {
				all.push(f(item));
			}
		}));

		let (dlock, dcvar) = &*done_cond;
		let mut done = dlock.lock().unwrap();
		while *done < bg_count {
			done = dcvar.wait(done).unwrap();
		}

		if let Err(payload) = caller_res {
			std::panic::resume_unwind(payload);
		}
		if let Some(payload) = panic_slot.lock().unwrap().take() {
			std::panic::resume_unwind(payload);
		}

		let mut locked = outputs.lock().unwrap();
		for slot in locked.iter_mut() {
			all.extend(slot.take().unwrap());
		}
		all
	}
}

impl Drop for WorkerPool {
	fn drop(&mut self) {
		{
			let (lock, cvar) = &*self.shared;
			let mut state = lock.lock().unwrap();
			state.shutdown = true;
			cvar.notify_all();
		}
		for handle in self.workers.drain(..) {
			let _ = handle.join();
		}
	}
}
