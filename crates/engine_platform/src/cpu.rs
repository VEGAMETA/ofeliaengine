//! CPU topology from `GetSystemCpuSetInformation` (CLAUDE.md §5: hybrid CPUs).
//!
//! A *CPU set* is Windows' name for one logical processor as seen by the scheduler. Each
//! carries an efficiency class: on hybrid CPUs (Intel P/E cores, some Zen 5 designs)
//! higher classes are faster cores; on homogeneous CPUs every set has class 0. Threads are
//! steered with [`crate::thread::set_current_thread_cpu_sets`], which is a soft
//! preference the scheduler honors, unlike hard affinity masks.

use std::io;
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
use windows_sys::Win32::System::SystemInformation::{
    CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessAffinityMask, GetProcessDefaultCpuSets,
};

/// One logical processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuSet {
    /// Id for [`crate::thread::set_current_thread_cpu_sets`].
    pub id: u32,
    /// Processor group.
    pub group: u16,
    /// Logical processor index within the group.
    pub logical_index: u8,
    /// Physical core index (SMT siblings share it).
    pub core_index: u8,
    /// Last-level cache index (cores sharing an L3 share it).
    pub last_level_cache: u8,
    /// NUMA node.
    pub numa_node: u8,
    /// Efficiency class: higher is faster. All zero on homogeneous CPUs.
    pub efficiency_class: u8,
    /// Scheduling class (a hint for how aggressively the OS schedules on this set).
    pub scheduling_class: u8,
    /// The core is parked by power management right now.
    pub parked: bool,
    /// Reserved for exclusive use by some process.
    pub allocated: bool,
    /// When [`Self::allocated`] is true, whether the reservation belongs to this process.
    pub allocated_to_target_process: bool,
    /// Reserved for real-time use.
    pub realtime: bool,
}

/// All CPU sets of the system.
#[derive(Debug, Clone)]
pub struct CpuTopology {
    sets: Vec<CpuSet>,
}

impl CpuTopology {
    /// Queries the topology for the current process.
    pub fn query() -> io::Result<Self> {
        let mut needed = 0u32;
        // SAFETY: a null buffer with length 0 asks for the required size.
        let ok = unsafe {
            GetSystemCpuSetInformation(
                core::ptr::null_mut(),
                0,
                &mut needed,
                GetCurrentProcess(),
                0,
            )
        };
        if ok == 0 {
            // SAFETY: reads the calling thread's last-error value.
            let error = unsafe { GetLastError() };
            if error != ERROR_INSUFFICIENT_BUFFER {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
        }
        // u64 elements keep the buffer 8-byte aligned for the records.
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        let mut returned = 0u32;
        // SAFETY: `buffer` has at least `needed` bytes.
        let ok = unsafe {
            GetSystemCpuSetInformation(
                buffer.as_mut_ptr().cast(),
                needed,
                &mut returned,
                GetCurrentProcess(),
                0,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        let bytes = buffer.as_ptr().cast::<u8>();
        let mut sets = Vec::new();
        let mut offset = 0usize;
        while offset + 8 <= returned as usize {
            // SAFETY: each record starts with its `Size` and `Type` (two u32); the records
            // lie within the `returned` bytes the call wrote.
            let (size, kind) = unsafe {
                (
                    bytes.add(offset).cast::<u32>().read_unaligned(),
                    bytes.add(offset + 4).cast::<i32>().read_unaligned(),
                )
            };
            if size == 0 {
                break;
            }
            if kind == CpuSetInformation
                && offset + core::mem::size_of::<SYSTEM_CPU_SET_INFORMATION>() <= returned as usize
            {
                // SAFETY: the record is at least a full `SYSTEM_CPU_SET_INFORMATION` and
                // its type says the `CpuSet` union member is active.
                let info = unsafe {
                    bytes
                        .add(offset)
                        .cast::<SYSTEM_CPU_SET_INFORMATION>()
                        .read_unaligned()
                };
                // SAFETY: `Type == CpuSetInformation` selects the `CpuSet` member; the
                // flag and scheduling-class unions are plain bytes.
                let (cpu, flags, scheduling_class) = unsafe {
                    let cpu = info.Anonymous.CpuSet;
                    (cpu, cpu.Anonymous1.AllFlags, cpu.Anonymous2.SchedulingClass)
                };
                sets.push(CpuSet {
                    id: cpu.Id,
                    group: cpu.Group,
                    logical_index: cpu.LogicalProcessorIndex,
                    core_index: cpu.CoreIndex,
                    last_level_cache: cpu.LastLevelCacheIndex,
                    numa_node: cpu.NumaNodeIndex,
                    efficiency_class: cpu.EfficiencyClass,
                    scheduling_class,
                    parked: flags & 0x1 != 0,
                    allocated: flags & 0x2 != 0,
                    allocated_to_target_process: flags & 0x4 != 0,
                    realtime: flags & 0x8 != 0,
                });
            }
            offset += size as usize;
        }
        Ok(Self { sets })
    }

    /// Builds a topology from explicit sets (tests, simulations of other machines).
    pub fn from_sets(sets: Vec<CpuSet>) -> Self {
        Self { sets }
    }

    /// All CPU sets (logical processors).
    pub fn sets(&self) -> &[CpuSet] {
        &self.sets
    }

    /// Highest efficiency class present: the fastest cores.
    pub fn max_efficiency_class(&self) -> u8 {
        self.sets
            .iter()
            .map(|s| s.efficiency_class)
            .max()
            .unwrap_or(0)
    }

    /// Whether the CPU mixes core types (P/E cores).
    pub fn is_hybrid(&self) -> bool {
        self.sets
            .iter()
            .any(|s| s.efficiency_class != self.max_efficiency_class())
    }

    /// Ids of all logical processors on the fastest cores. On homogeneous CPUs: all of
    /// them.
    pub fn performance_set_ids(&self) -> Vec<u32> {
        let class = self.max_efficiency_class();
        self.sets
            .iter()
            .filter(|s| s.efficiency_class == class)
            .map(|s| s.id)
            .collect()
    }

    /// Ids of all logical processors on slower (efficiency) cores. Empty on homogeneous
    /// CPUs.
    pub fn efficiency_set_ids(&self) -> Vec<u32> {
        let class = self.max_efficiency_class();
        self.sets
            .iter()
            .filter(|s| s.efficiency_class != class)
            .map(|s| s.id)
            .collect()
    }

    /// Number of physical cores, optionally only of one efficiency class.
    pub fn physical_cores(&self, efficiency_class: Option<u8>) -> usize {
        let mut cores: Vec<(u16, u8)> = self
            .sets
            .iter()
            .filter(|s| efficiency_class.is_none_or(|c| s.efficiency_class == c))
            .map(|s| (s.group, s.core_index))
            .collect();
        cores.sort_unstable();
        cores.dedup();
        cores.len()
    }

    /// Number of distinct last-level caches (CCDs/CCXs on AMD, clusters on Intel).
    pub fn last_level_caches(&self) -> usize {
        let mut caches: Vec<u8> = self.sets.iter().map(|s| s.last_level_cache).collect();
        caches.sort_unstable();
        caches.dedup();
        caches.len()
    }

    /// Number of distinct processor groups.
    pub fn groups(&self) -> usize {
        let mut groups: Vec<u16> = self.sets.iter().map(|s| s.group).collect();
        groups.sort_unstable();
        groups.dedup();
        groups.len()
    }

    /// Number of distinct NUMA nodes.
    pub fn numa_nodes(&self) -> usize {
        let mut nodes: Vec<u8> = self.sets.iter().map(|s| s.numa_node).collect();
        nodes.sort_unstable();
        nodes.dedup();
        nodes.len()
    }

    /// Filters this topology down to logical processors actually available to the current
    /// process: excludes sets reserved exclusively for other processes, honors
    /// `GetProcessDefaultCpuSets` when set, and honors `GetProcessAffinityMask` on
    /// single-group processes. Falls back to `self.clone()` if filtering yields empty.
    pub fn available_for_process(&self) -> Self {
        let default_ids = process_default_cpu_sets().unwrap_or_default();
        let single_group = self.sets.iter().all(|s| s.group == 0);
        let affinity_mask = if single_group {
            process_affinity_mask()
        } else {
            None
        };
        self.filter_available(
            (!default_ids.is_empty()).then_some(default_ids.as_slice()),
            affinity_mask,
        )
    }

    /// Pure filtering helper for [`Self::available_for_process`] and unit tests.
    pub fn filter_available(
        &self,
        default_cpu_sets: Option<&[u32]>,
        group0_affinity_mask: Option<usize>,
    ) -> Self {
        let filtered: Vec<CpuSet> = self
            .sets
            .iter()
            .copied()
            .filter(|s| !s.allocated || s.allocated_to_target_process)
            .filter(|s| default_cpu_sets.is_none_or(|allowed| allowed.contains(&s.id)))
            .filter(|s| {
                group0_affinity_mask.is_none_or(|mask| {
                    if s.group != 0 {
                        true
                    } else if usize::from(s.logical_index) < usize::BITS as usize {
                        (mask & (1usize << s.logical_index)) != 0
                    } else {
                        false
                    }
                })
            })
            .collect();
        if filtered.is_empty() {
            self.clone()
        } else {
            Self { sets: filtered }
        }
    }

    /// Returns one primary logical CPU set ID per distinct physical core `(group, core_index)`,
    /// optionally restricted to `efficiency_class`. Never assumes even/odd logical numbering:
    /// picks the highest `scheduling_class` sibling per physical core (tie-breaking by lowest
    /// `logical_index`), ordered by `(numa_node, last_level_cache, group, core_index)`.
    pub fn primary_logical_per_core_ids(&self, efficiency_class: Option<u8>) -> Vec<u32> {
        let mut by_core: Vec<CpuSet> = self
            .sets
            .iter()
            .copied()
            .filter(|s| efficiency_class.is_none_or(|c| s.efficiency_class == c))
            .collect();
        // Sort so each physical core's best representative appears first.
        by_core.sort_unstable_by(|a, b| {
            (a.numa_node, a.last_level_cache, a.group, a.core_index)
                .cmp(&(b.numa_node, b.last_level_cache, b.group, b.core_index))
                .then_with(|| b.scheduling_class.cmp(&a.scheduling_class))
                .then_with(|| a.logical_index.cmp(&b.logical_index))
        });
        let mut ids = Vec::new();
        let mut last_core: Option<(u16, u8)> = None;
        for s in by_core {
            let key = (s.group, s.core_index);
            if last_core != Some(key) {
                ids.push(s.id);
                last_core = Some(key);
            }
        }
        ids
    }

    /// One-line summary for logs and reports, for example
    /// `16 logical / 8 cores, 1 LLC, homogeneous`.
    pub fn summary(&self) -> String {
        let mut text = format!(
            "{} logical / {} cores, {} LLC",
            self.sets.len(),
            self.physical_cores(None),
            self.last_level_caches()
        );
        if self.is_hybrid() {
            let class = self.max_efficiency_class();
            let p = self.physical_cores(Some(class));
            let e = self.physical_cores(None) - p;
            text += &format!(", hybrid: {p} performance + {e} efficiency cores");
        } else {
            text += ", homogeneous";
        }
        text
    }
}

fn process_default_cpu_sets() -> io::Result<Vec<u32>> {
    let mut required = 0u32;
    // SAFETY: querying required buffer length with null pointer and length 0.
    let ok = unsafe {
        GetProcessDefaultCpuSets(GetCurrentProcess(), core::ptr::null_mut(), 0, &mut required)
    };
    if ok == 0 {
        // SAFETY: reads calling thread's Win32 last-error code.
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
    }
    if required == 0 {
        return Ok(Vec::new());
    }
    let mut ids = vec![0u32; required as usize];
    let mut returned = 0u32;
    // SAFETY: `ids` has capacity `required` elements.
    let ok = unsafe {
        GetProcessDefaultCpuSets(
            GetCurrentProcess(),
            ids.as_mut_ptr(),
            required,
            &mut returned,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    ids.truncate(returned as usize);
    Ok(ids)
}

fn process_affinity_mask() -> Option<usize> {
    let mut process_mask = 0usize;
    let mut system_mask = 0usize;
    // SAFETY: valid writable pointers and pseudo-handle from `GetCurrentProcess`.
    let ok =
        unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process_mask, &mut system_mask) };
    (ok != 0 && process_mask != 0).then_some(process_mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(id: u32, core: u8, class: u8, llc: u8) -> CpuSet {
        CpuSet {
            id,
            group: 0,
            logical_index: id as u8,
            core_index: core,
            last_level_cache: llc,
            numa_node: 0,
            efficiency_class: class,
            scheduling_class: 0,
            parked: false,
            allocated: false,
            allocated_to_target_process: false,
            realtime: false,
        }
    }

    #[test]
    fn query_returns_the_logical_processors() {
        let topology = CpuTopology::query().unwrap();
        let logical = std::thread::available_parallelism().unwrap().get();
        assert_eq!(topology.sets().len(), logical);
        let mut ids: Vec<u32> = topology.sets().iter().map(|s| s.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), logical, "CPU set ids are unique");
        assert!(topology.physical_cores(None) >= 1);
        assert!(!topology.performance_set_ids().is_empty());
        assert!(!topology.summary().is_empty());
    }

    #[test]
    fn hybrid_topology_is_split_by_efficiency_class() {
        // 2 P-cores with SMT (class 1) + 4 E-cores (class 0), like a small Intel hybrid.
        let topology = CpuTopology::from_sets(vec![
            set(256, 0, 1, 0),
            set(257, 0, 1, 0),
            set(258, 1, 1, 0),
            set(259, 1, 1, 0),
            set(260, 2, 0, 0),
            set(261, 3, 0, 0),
            set(262, 4, 0, 0),
            set(263, 5, 0, 0),
        ]);
        assert!(topology.is_hybrid());
        assert_eq!(topology.max_efficiency_class(), 1);
        assert_eq!(topology.performance_set_ids(), vec![256, 257, 258, 259]);
        assert_eq!(topology.efficiency_set_ids(), vec![260, 261, 262, 263]);
        assert_eq!(topology.physical_cores(Some(1)), 2);
        assert_eq!(topology.physical_cores(None), 6);
        assert_eq!(
            topology.summary(),
            "8 logical / 6 cores, 1 LLC, hybrid: 2 performance + 4 efficiency cores"
        );
    }

    #[test]
    fn homogeneous_topology() {
        let topology =
            CpuTopology::from_sets(vec![set(1, 0, 0, 0), set(2, 0, 0, 0), set(3, 1, 0, 1)]);
        assert!(!topology.is_hybrid());
        assert!(topology.efficiency_set_ids().is_empty());
        assert_eq!(
            topology.summary(),
            "3 logical / 2 cores, 2 LLC, homogeneous"
        );
    }

    #[test]
    fn primary_per_core_and_availability_do_not_assume_even_smt_numbering() {
        // Non-even SMT siblings: core 0 has L0 & L4, core 1 has L1 & L5 (with higher scheduling
        // class on L5), core 2 has L2 (reserved for another process) & L6 (available).
        let mut sets = vec![
            CpuSet {
                logical_index: 0,
                scheduling_class: 1,
                ..set(100, 0, 0, 0)
            },
            CpuSet {
                logical_index: 4,
                scheduling_class: 0,
                ..set(104, 0, 0, 0)
            },
            CpuSet {
                logical_index: 1,
                scheduling_class: 0,
                ..set(101, 1, 0, 0)
            },
            CpuSet {
                logical_index: 5,
                scheduling_class: 2,
                ..set(105, 1, 0, 0)
            },
            CpuSet {
                logical_index: 2,
                allocated: true,
                allocated_to_target_process: false,
                ..set(102, 2, 0, 1)
            },
            CpuSet {
                logical_index: 6,
                ..set(106, 2, 0, 1)
            },
        ];
        // Second processor group on NUMA node 1.
        sets.push(CpuSet {
            group: 1,
            logical_index: 0,
            numa_node: 1,
            ..set(200, 0, 0, 2)
        });
        let topo = CpuTopology::from_sets(sets);
        assert_eq!(topo.groups(), 2);
        assert_eq!(topo.numa_nodes(), 2);

        let avail = topo.filter_available(None, None);
        // L2 (id 102) was excluded as allocated to another process; L6 (106) stays.
        assert_eq!(avail.sets().len(), 6);
        assert_eq!(avail.physical_cores(None), 4);
        assert_eq!(
            avail.primary_logical_per_core_ids(None),
            vec![100, 105, 106, 200]
        );

        // Restrict via process default CPU sets (like simulated 2-core config).
        let restricted = topo.filter_available(Some(&[100, 104, 101, 105]), None);
        assert_eq!(restricted.physical_cores(None), 2);
        assert_eq!(restricted.sets().len(), 4);
        assert_eq!(
            restricted.primary_logical_per_core_ids(None),
            vec![100, 105]
        );
    }
}
