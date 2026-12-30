use super::*;

impl Evaluation<'_, '_> {
    pub(super) fn sample_blend(
        &mut self,
        slot: usize,
        weights: [(usize, f64); 3],
        time_sync: BlendTimeSync,
        span: Span,
    ) -> Result<Pose, EvalError> {
        let mut phase_cycles = 0.;
        let sync = if let Some(binding) = self.slot_sync_group(slot).cloned() {
            let step = self.resolve_sync_group_step(&binding, span)?;
            if let Some(step) = step {
                phase_cycles = step.after - step.before;
            }
            step
        } else if time_sync == BlendTimeSync::Phase
            && let Some(period) = self.weighted_period(&weights)?
        {
            let before = match self.scratch.nodes[slot] {
                NodeState::Blend { cycles } | NodeState::Blend2D { cycles, .. } => cycles,
                _ => 0.,
            };
            phase_cycles = span.len().as_secs_f64() / period.as_secs_f64();
            Some(SyncStep {
                before,
                after: before + phase_cycles,
                period,
            })
        } else {
            None
        };
        if let Some(step) = sync {
            match &mut self.scratch.nodes[slot] {
                NodeState::Blend2D { cycles, .. } => *cycles = step.after,
                state => *state = NodeState::Blend { cycles: step.after },
            }
        }
        let mut active = weights
            .into_iter()
            .filter(|&(_, weight)| weight > 0.0)
            .peekable();
        let Some((child, weight)) = active.next() else {
            return Ok(self.scratch.poses.take());
        };
        let mut first = self.visit_blend_child(child, span, weight, sync)?;
        if active.peek().is_none() {
            first.phase_cycles = phase_cycles;
            return Ok(first);
        }
        let mut inputs = self.scratch.poses.take_inputs();
        inputs.push((weight, first));
        for (child, weight) in active {
            match self.visit_blend_child(child, span, weight, sync) {
                Ok(pose) => inputs.push((weight, pose)),
                Err(error) => {
                    self.scratch.poses.recycle_inputs(inputs);
                    return Err(error);
                }
            }
        }
        let motion = if self.root.is_some() {
            let mut motion = MotionBlend::new(self.scratch.masks.len());
            for (weight, pose) in &inputs {
                motion.add(pose.motion, *weight, &self.scratch.motions);
            }
            motion.finish(&mut self.scratch.motions)?
        } else {
            None
        };
        self.finish_mix(inputs, motion, phase_cycles, false)
    }

    pub(super) fn finish_mix(
        &mut self,
        mut inputs: Vec<(f64, Pose)>,
        motion: Option<crate::graph::pose::Motion>,
        phase_cycles: f64,
        crossfade: bool,
    ) -> Result<Pose, EvalError> {
        let fields = self
            .bindings
            .with_pending(&self.scratch.pending_bindings)
            .with_world(self.world, None);
        let result = if inputs.len() == 1 {
            Ok(inputs.swap_remove(0).1)
        } else {
            self.scratch.poses.blend(&mut inputs, fields, crossfade)
        };
        self.scratch.poses.recycle_inputs(inputs);
        let mut pose = result?;
        pose.motion = motion;
        pose.phase_cycles = phase_cycles;
        Ok(pose)
    }

    fn visit_blend_child(
        &mut self,
        child: usize,
        span: Span,
        weight: f64,
        sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
        if let Some(sync) = sync
            && let Node::Clip(clip) = self.data.nodes[child].kind
        {
            self.scratch.influences.push(Influence::Constant(weight));
            let pose = self.sample_clip(child, clip, span, Some(sync));
            self.scratch.influences.pop();
            pose
        } else {
            self.visit_influenced(child, span, Influence::Constant(weight))
        }
    }

    pub(super) fn visit_influenced(
        &mut self,
        slot: usize,
        span: Span,
        influence: Influence,
    ) -> Result<Pose, EvalError> {
        self.scratch.influences.push(influence);
        let pose = self.visit(slot, span);
        self.scratch.influences.pop();
        pose
    }

    pub(super) fn blend_weights(&mut self, slot: usize) -> [(usize, f64); 3] {
        match &self.data.nodes[slot].kind {
            Node::Blend1D {
                parameter,
                positions,
                children,
                ..
            } => {
                let [left, right] = weights_1d(positions, self.float(*parameter))
                    .map(|(index, weight)| (children[index], weight));
                [left, right, (children[0], 0.0)]
            }
            Node::Blend2D {
                x,
                y,
                space,
                children,
                ..
            } => {
                let query = Vec2::new(self.float(*x), self.float(*y));
                let state = &mut self.scratch.nodes[slot];
                if !matches!(state, NodeState::Blend2D { .. }) {
                    *state = NodeState::Blend2D {
                        cycles: 0.0,
                        face: None,
                        hull_edge: None,
                    };
                }
                let NodeState::Blend2D {
                    face, hull_edge, ..
                } = state
                else {
                    unreachable!()
                };
                space
                    .weights_with_hint(query, face, hull_edge)
                    .map(|(index, weight)| (children[index], weight))
            }
            _ => unreachable!("only blend nodes have blend weights"),
        }
    }
}
