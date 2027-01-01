use winit::monitor::MonitorHandle;

use crate::{MonitorInfo, Monitors, WindowId};

use super::{AppRunError, WinitApp};

impl WinitApp {
    pub(super) fn refresh_monitors(&mut self, window: WindowId) -> Result<(), AppRunError> {
        if !self.is_healthy_live() || !self.native_resumed {
            return Ok(());
        }
        let Some(native) = self.platform_windows.get(&window) else {
            return Ok(());
        };
        let mut handles: Vec<_> = native.available_monitors().collect();
        let primary = native.primary_monitor();
        if let Some(monitor) = &primary {
            monitor_index(&mut handles, monitor.clone());
        }
        let current = self
            .platform_windows
            .iter()
            .filter_map(|(&id, window)| {
                let monitor = window.current_monitor()?;
                Some((id, monitor_index(&mut handles, monitor)))
            })
            .collect();
        let available = handles
            .iter()
            .map(|monitor| {
                let size = monitor.size();
                MonitorInfo {
                    name: monitor.name(),
                    physical_width: size.width,
                    physical_height: size.height,
                    refresh_rate_millihertz: monitor.refresh_rate_millihertz(),
                    scale_factor: crate::sanitize_scale_factor(monitor.scale_factor()),
                    is_primary: primary.as_ref() == Some(monitor),
                }
            })
            .collect();
        let snapshot = Monitors { available, current };
        if self.runtime.world().get_resource::<Monitors>() == Some(&snapshot) {
            // Unchanged monitor data needs no additional frame request.
            return Ok(());
        }
        self.with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.insert_resource(snapshot));
            Ok::<_, std::convert::Infallible>(())
        })
    }
}

fn monitor_index(handles: &mut Vec<MonitorHandle>, monitor: MonitorHandle) -> usize {
    if let Some(index) = handles.iter().position(|handle| *handle == monitor) {
        return index;
    }
    let index = handles.len();
    handles.push(monitor);
    index
}
