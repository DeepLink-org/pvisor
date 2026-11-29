// SPDX-License-Identifier: MPL-2.0

#![expect(dead_code)]

use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ostd::{
    cpu::{CpuId, CpuSet},
    sync::{WaitQueue, Waiter},
    task::Task,
};

use super::{WorkItem, WorkPriority, WorkQueue, simple_scheduler::SimpleScheduler, worker::Worker};
use crate::{
    prelude::*,
    sched::{Nice, SchedPolicy},
    thread::{AsThread, kernel_thread::ThreadOptions},
};

/// A pool of workers.
///
/// The `WorkerPool` maintains workers created from different CPUs, while clustering workers
/// from the same CPU into a `LocalWorkerPool` for better management.
pub(crate) struct WorkerPool {
    local_pools: Vec<Arc<LocalWorkerPool>>,
    /// Monitor invokes `schedule()` in WorkerScheduler to determine whether there is a need for
    /// adding or removing workers.
    monitor: Arc<Monitor>,
    priority: WorkPriority,
    cpu_set: CpuSet,
    scheduler: Arc<dyn WorkerScheduler>,
    work_queues: SpinLock<Vec<Arc<WorkQueue>>>,
}

/// A set of workers for a specific CPU.
pub(crate) struct LocalWorkerPool {
    cpu_id: CpuId,
    idle_wait_queue: WaitQueue,
    parent: Weak<WorkerPool>,
    /// A liveness check for LocalWorkerPool. The monitor periodically clears heartbeat,
    /// and when a worker completes an item, it will be set to indicate that there is still
    /// an active worker. If there is no heartbeats and there are still pending work items,
    /// it suggests that more workers are needed.
    heartbeat: AtomicBool,
    workers: SpinLock<VecDeque<Arc<Worker>>>,
}

/// Schedule `Workers` for a `WorkerPool`.
///
/// Having an excessive number of Workers in WorkerPool may result in wastage of system
/// resources, while a shortage of workers may lead to longer response time for workitems.
/// A well-designed WorkerScheduler must strike a balance between resource utilization and response time.
pub(crate) trait WorkerScheduler: Sync + Send {
    /// Schedule workers in a worker pool. This needs to solve two problems: when to increase or decrease
    /// workers, and how to add or remove workers to keep the number of workers in a reasonable range.
    fn schedule(&self);
}

/// The `Monitor` is responsible for monitoring the `WorkerPool` for scheduling needs.
///
/// Currently, it only performs a liveness check, and attempts to schedule when no workers
/// are found processing in the pool.
pub(crate) struct Monitor {
    worker_pool: Weak<WorkerPool>,
    bound_task: Arc<Task>,
    work_available: WaitQueue,
}

impl LocalWorkerPool {
    fn new(worker_pool: Weak<WorkerPool>, cpu_id: CpuId) -> Self {
        LocalWorkerPool {
            cpu_id,
            idle_wait_queue: WaitQueue::new(),
            parent: worker_pool,
            heartbeat: AtomicBool::new(false),
            workers: SpinLock::new(VecDeque::new()),
        }
    }

    fn add_worker(&self) {
        let worker = Worker::new(self.parent.clone(), self.cpu_id);
        self.workers.disable_irq().lock().push_back(worker.clone());
        worker.bound_task().as_thread().unwrap().run();
    }

    fn remove_worker(&self) {
        let mut workers = self.workers.disable_irq().lock();
        for (index, worker) in workers.iter().enumerate() {
            if worker.is_idle() {
                worker.destroy();
                workers.remove(index);
                break;
            }
        }
    }

    fn wake_worker(&self) -> bool {
        self.idle_wait_queue.wake_one()
    }

    fn has_workers(&self) -> bool {
        !self.workers.disable_irq().lock().is_empty()
    }

    fn has_pending_work_items(&self) -> bool {
        self.parent
            .upgrade()
            .unwrap()
            .has_pending_work_items(self.cpu_id)
    }

    fn heartbeat(&self) -> bool {
        self.heartbeat.load(Ordering::Acquire)
    }

    fn set_heartbeat(&self, heartbeat: bool) {
        self.heartbeat.store(heartbeat, Ordering::Release);
    }

    fn idle_current_worker(&self, worker: Arc<Worker>) {
        self.idle_wait_queue
            .wait_until(|| (worker.is_destroying() || self.has_pending_work_items()).then_some(0));
    }

    fn destroy_all_workers(&self) {
        for worker in self.workers.disable_irq().lock().iter() {
            worker.destroy();
        }
        self.idle_wait_queue.wake_all();
    }
}

impl WorkerPool {
    pub(crate) fn new(priority: WorkPriority, cpu_set: CpuSet) -> Arc<Self> {
        Arc::new_cyclic(|pool_ref| {
            let mut local_pools = Vec::new();
            for cpu_id in cpu_set.iter() {
                local_pools.push(Arc::new(LocalWorkerPool::new(pool_ref.clone(), cpu_id)));
            }
            WorkerPool {
                local_pools,
                monitor: Monitor::new(pool_ref.clone(), &priority),
                priority,
                cpu_set,
                scheduler: Arc::new(SimpleScheduler::new(pool_ref.clone())),
                work_queues: SpinLock::new(Vec::new()),
            }
        })
    }

    pub(crate) fn run(&self) {
        self.monitor.run();
    }

    /// Makes a newly pending `item` reach a worker.
    ///
    /// A local wake needs no IPI and does not preempt the submitter. A busy
    /// local worker drains the item when its current one returns; the monitor
    /// only covers a worker that blocks for longer than its stall period.
    pub(super) fn notify_work(&self, item: &WorkItem) {
        if self.polled() {
            return;
        }
        let current = CpuId::current_racy();
        if item.is_valid_cpu(current)
            && let Some(local) = self.local_pools.iter().find(|l| l.cpu_id == current)
        {
            if local.wake_worker() {
                return;
            }
            if local.has_workers() {
                self.monitor.work_available.wake_one();
                return;
            }
        }
        for local in &self.local_pools {
            if item.is_valid_cpu(local.cpu_id) && local.wake_worker() {
                return;
            }
        }
        self.monitor.work_available.wake_one();
    }

    fn has_backlog(&self) -> bool {
        self.local_pools
            .iter()
            .any(|local| self.has_pending_work_items(local.cpu_id))
    }

    // EXPERIMENT: pre-#223 SMP behaviour for the normal pool.
    fn polled(&self) -> bool {
        ostd::cpu::num_cpus() > 1 && self.priority == WorkPriority::Normal
    }

    fn add_missing_workers(&self) {
        for local in &self.local_pools {
            if !local.has_workers() && self.has_pending_work_items(local.cpu_id) {
                local.add_worker();
            }
        }
    }

    pub(crate) fn assign_work_queue(&self, work_queue: Arc<WorkQueue>) {
        self.work_queues.disable_irq().lock().push(work_queue);
    }

    pub(crate) fn has_pending_work_items(&self, request_cpu: CpuId) -> bool {
        self.work_queues
            .disable_irq()
            .lock()
            .iter()
            .any(|work_queue| work_queue.has_pending_work_items(request_cpu))
    }

    pub(crate) fn schedule(&self) {
        self.scheduler.schedule();
    }

    pub(crate) fn num_workers(&self, cpu_id: CpuId) -> u16 {
        self.local_pool(cpu_id).workers.disable_irq().lock().len() as u16
    }

    pub(crate) fn cpu_set(&self) -> &CpuSet {
        &self.cpu_set
    }

    pub(super) fn fetch_pending_work_item(&self, request_cpu: CpuId) -> Option<Arc<WorkItem>> {
        for work_queue in self.work_queues.disable_irq().lock().iter() {
            let item = work_queue.dequeue(request_cpu);
            if item.is_some() {
                return item;
            }
        }
        None
    }

    fn local_pool(&self, cpu_id: CpuId) -> &Arc<LocalWorkerPool> {
        self.local_pools
            .iter()
            .find(|local_pool: &&Arc<LocalWorkerPool>| local_pool.cpu_id == cpu_id)
            .unwrap()
    }

    pub(super) fn wake_worker(&self, cpu_id: CpuId) -> bool {
        self.local_pool(cpu_id).wake_worker()
    }

    pub(super) fn add_worker(&self, cpu_id: CpuId) {
        self.local_pool(cpu_id).add_worker();
    }

    pub(super) fn remove_worker(&self, cpu_id: CpuId) {
        self.local_pool(cpu_id).remove_worker();
    }

    pub(super) fn is_high_priority(&self) -> bool {
        self.priority == WorkPriority::High
    }

    pub(super) fn heartbeat(&self, cpu_id: CpuId) -> bool {
        self.local_pool(cpu_id).heartbeat()
    }

    pub(super) fn set_heartbeat(&self, cpu_id: CpuId, heartbeat: bool) {
        self.local_pool(cpu_id).set_heartbeat(heartbeat)
    }

    pub(super) fn idle_current_worker(&self, cpu_id: CpuId, worker: Arc<Worker>) {
        self.local_pool(cpu_id).idle_current_worker(worker);
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        for local_pool in self.local_pools.iter() {
            local_pool.destroy_all_workers();
        }
        self.monitor.work_available.wake_one();
    }
}

impl Monitor {
    pub(crate) fn new(worker_pool: Weak<WorkerPool>, priority: &WorkPriority) -> Arc<Self> {
        Arc::new_cyclic(|monitor_ref| {
            let weal_monitor = monitor_ref.clone();
            let task_fn = Box::new(move || {
                let current_monitor: Arc<Monitor> = weal_monitor.upgrade().unwrap();
                current_monitor.run_monitor_loop();
            });
            let cpu_affinity = CpuSet::new_full();
            let sched_policy = SchedPolicy::Fair(match priority {
                WorkPriority::High => Nice::MIN,
                WorkPriority::Normal => Nice::default(),
            });
            let bound_task = ThreadOptions::new(task_fn)
                .cpu_affinity(cpu_affinity)
                .sched_policy(sched_policy)
                .build();
            Self {
                worker_pool,
                bound_task,
                work_available: WaitQueue::new(),
            }
        })
    }

    pub(crate) fn run(&self) {
        self.bound_task.as_thread().unwrap().run()
    }

    fn run_monitor_loop(self: &Arc<Self>) {
        let (sleep_waiter, _) = Waiter::new_pair();
        let sleep_duration = Duration::from_millis(100);
        if self.worker_pool.upgrade().is_some_and(|pool| pool.polled()) {
            loop {
                let Some(worker_pool) = self.worker_pool.upgrade() else {
                    return;
                };
                worker_pool.schedule();
                for local_pool in worker_pool.local_pools.iter() {
                    local_pool.set_heartbeat(false);
                }
                drop(worker_pool);
                let _ =
                    sleep_waiter.wait_until_or_timeout(|| -> Option<()> { None }, &sleep_duration);
            }
        }
        loop {
            self.work_available.wait_until(|| {
                self.worker_pool
                    .upgrade()
                    .is_none_or(|pool| pool.has_backlog())
                    .then_some(())
            });
            let Some(worker_pool) = self.worker_pool.upgrade() else {
                return;
            };
            worker_pool.add_missing_workers();
            drop(worker_pool);
            // Add workers only after a full period without a completed item.
            loop {
                let Some(worker_pool) = self.worker_pool.upgrade() else {
                    return;
                };
                for local_pool in worker_pool.local_pools.iter() {
                    local_pool.set_heartbeat(false);
                }
                drop(worker_pool);
                let _ =
                    sleep_waiter.wait_until_or_timeout(|| -> Option<()> { None }, &sleep_duration);
                let Some(worker_pool) = self.worker_pool.upgrade() else {
                    return;
                };
                if !worker_pool.has_backlog() {
                    break;
                }
                worker_pool.schedule();
            }
        }
    }
}
