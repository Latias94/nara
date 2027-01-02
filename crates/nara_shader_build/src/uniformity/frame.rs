//! Evaluate one function invocation under its caller's control flow and argument uniformity.

use super::{
    Analyzer, Argument, CallContext, CallSummary, ErrorKind, Flow, MAX_ANALYSIS_DEPTH, Pointee,
    State, Uniformity, UniformityError, global_memory_uniformity, is_workgroup_input, join_paths,
};
use naga::{
    Barrier, Block, DerivativeAxis, DerivativeControl, Expression, Function, GatherMode, Handle,
    ImageClass, ImageQuery, SampleLevel, Span, Statement, StorageAccess, SwitchCase, TypeInner,
    valid::FunctionInfo,
};
use std::collections::HashMap;

impl<'a> Analyzer<'a> {
    /// Naga locals start with constant, override, or implicit zero initializers.
    /// Runtime initializers are `Store` statements at the declaration site.
    pub(super) fn run(
        &mut self,
        function: &'a Function,
        info: &'a FunctionInfo,
        arguments: &[Argument],
        mut variables: Vec<Uniformity>,
        uniform: bool,
        span: Span,
    ) -> Result<CallSummary, UniformityError> {
        self.spend(
            1 + function.expressions.len() + function.local_variables.len() + arguments.len(),
            span,
        )?;
        let local_start = variables.len();
        variables.resize(
            local_start + function.local_variables.len(),
            Uniformity::Uniform,
        );
        let derivative_errors = function
            .diagnostic_filter_leaf
            .or(self.module.diagnostic_filter_leaf)
            .is_none_or(|leaf| self.derivative_errors[leaf.index()]);
        let mut frame = Frame {
            analyzer: self,
            function,
            info,
            arguments,
            local_start,
            span,
            derivative_errors,
            values: vec![Uniformity::Uniform; function.expressions.len()],
        };
        let mut flow = frame.block(&function.body, State { variables, uniform })?;
        join_paths(&mut flow.returned, flow.next, self, span)?;
        Ok(CallSummary {
            returned: flow.returned.map(|mut state| {
                state.variables.truncate(local_start);
                state.variables
            }),
            return_value: flow.return_value,
        })
    }
}

struct Frame<'a, 'context> {
    analyzer: &'context mut Analyzer<'a>,
    function: &'a Function,
    info: &'a FunctionInfo,
    arguments: &'context [Argument],
    local_start: usize,
    span: Span,
    derivative_errors: bool,
    /// Emissions dominate their uses and are evaluated again on each analysis iteration.
    values: Vec<Uniformity>,
}

impl Frame<'_, '_> {
    fn block(&mut self, block: &Block, state: State) -> Result<Flow, UniformityError> {
        if self.analyzer.depth == MAX_ANALYSIS_DEPTH {
            return Err(UniformityError::analysis_limit(self.span));
        }
        self.analyzer.spend(1, self.span)?;
        self.analyzer.depth += 1;
        let flow = self.block_statements(block, state);
        self.analyzer.depth -= 1;
        flow
    }

    fn block_statements(&mut self, block: &Block, state: State) -> Result<Flow, UniformityError> {
        let mut flow = Flow::next(state);
        for (statement, &span) in block.span_iter() {
            let Some(state) = flow.next.take() else {
                break;
            };
            let span = if span.is_defined() { span } else { self.span };
            self.analyzer.spend(1, span)?;
            flow.join(self.statement(statement, span, state)?, self.analyzer, span)?;
        }
        Ok(flow)
    }

    fn statement(
        &mut self,
        statement: &Statement,
        span: Span,
        mut state: State,
    ) -> Result<Flow, UniformityError> {
        match statement {
            Statement::Emit(expressions) => {
                for handle in expressions.clone() {
                    self.analyzer.spend(1, span)?;
                    self.values[handle.index()] = self.emit(handle, &state)?;
                }
            }
            Statement::Block(block) => return self.block(block, state),
            Statement::If {
                condition,
                accept,
                reject,
            } => {
                let condition = self.value(*condition);
                let parent_uniform = state.uniform;
                state.uniform &= condition == Uniformity::Uniform;
                let accept_state = state.fork(self.analyzer, span)?;
                let mut flow = self.block(accept, accept_state)?;
                flow.join(self.block(reject, state)?, self.analyzer, span)?;
                flow.rejoin(parent_uniform);
                return Ok(flow);
            }
            Statement::Switch { selector, cases } => {
                return self.switch(state, self.value(*selector), cases, span);
            }
            Statement::Loop {
                body,
                continuing,
                break_if,
            } => return self.loop_flow(state, body, continuing, *break_if, span),
            Statement::Break => {
                return Ok(Flow {
                    broken: Some(state),
                    ..Flow::default()
                });
            }
            Statement::Continue => {
                return Ok(Flow {
                    continued: Some(state),
                    ..Flow::default()
                });
            }
            Statement::Return { value } => {
                return Ok(Flow {
                    return_value: value.map_or(Uniformity::Uniform, |value| {
                        self.value(value)
                            .join(Uniformity::from_control(state.uniform))
                    }),
                    returned: Some(state),
                    ..Flow::default()
                });
            }
            // WGSL discard demotes an invocation to a helper and falls through.
            Statement::Kill => {}
            Statement::Store { pointer, value } => {
                if let Pointee::Variable { slot, whole } = self.pointee(*pointer) {
                    let value = self
                        .value(*value)
                        .join(self.value(*pointer))
                        .join(Uniformity::from_control(state.uniform));
                    let current = &mut state.variables[slot];
                    *current = if whole { value } else { current.join(value) };
                }
            }
            Statement::Call {
                function,
                arguments,
                result,
            } => return self.call(state, *function, arguments, *result, span),
            Statement::ControlBarrier(flags) | Statement::MemoryBarrier(flags) => {
                let (scope, operation) = match *flags {
                    Barrier::WORK_GROUP => ("workgroup", "workgroupBarrier"),
                    Barrier::STORAGE => ("workgroup", "storageBarrier"),
                    Barrier::TEXTURE => ("workgroup", "textureBarrier"),
                    Barrier::SUB_GROUP => ("subgroup", "subgroupBarrier"),
                    _ => ("workgroup", "a barrier"),
                };
                require_uniform_scope(&state, span, scope, operation, HOIST)?;
            }
            Statement::WorkGroupUniformLoad { pointer, .. } => {
                const OPERATION: &str = "workgroupUniformLoad";
                require_uniform_scope(&state, span, "workgroup", OPERATION, HOIST)?;
                if self.value(*pointer) == Uniformity::NonUniform {
                    return Err(UniformityError {
                        span,
                        kind: ErrorKind::Operand {
                            operation: OPERATION,
                            operand: "pointer",
                        },
                    });
                }
            }
            Statement::SubgroupBallot { .. } => {
                require_uniform_scope(&state, span, "subgroup", "subgroupBallot", HOIST)?;
            }
            Statement::SubgroupCollectiveOperation { .. } => {
                require_uniform_scope(&state, span, "subgroup", "a subgroup operation", HOIST)?;
            }
            Statement::SubgroupGather { mode, .. } => {
                require_uniform_scope(&state, span, "subgroup", "a subgroup operation", HOIST)?;
                let required = match *mode {
                    GatherMode::ShuffleUp(delta) => Some((delta, "subgroupShuffleUp", "delta")),
                    GatherMode::ShuffleDown(delta) => Some((delta, "subgroupShuffleDown", "delta")),
                    GatherMode::ShuffleXor(mask) => Some((mask, "subgroupShuffleXor", "mask")),
                    // Naga already checks broadcast's const index. Shuffle permits varying indices.
                    _ => None,
                };
                if let Some((index, operation, operand)) = required
                    && self.value(index) == Uniformity::NonUniform
                {
                    return Err(UniformityError {
                        span,
                        kind: ErrorKind::Operand { operation, operand },
                    });
                }
            }
            Statement::SubgroupBallotFindBit {
                argument, result, ..
            } => {
                self.values[result.index()] = self.value(*argument);
            }
            Statement::ImageStore { .. }
            | Statement::Atomic { .. }
            | Statement::ImageAtomic { .. }
            | Statement::RayQuery { .. }
            | Statement::RayPipelineFunction(_)
            | Statement::HitObject { .. }
            | Statement::CooperativeStore { .. }
            | Statement::DebugPrintf { .. } => {}
        }
        Ok(Flow::next(state))
    }

    fn switch(
        &mut self,
        mut state: State,
        selector: Uniformity,
        cases: &[SwitchCase],
        span: Span,
    ) -> Result<Flow, UniformityError> {
        let parent_uniform = state.uniform;
        state.uniform &= selector == Uniformity::Uniform;
        let mut flow = Flow::default();
        let mut fallthrough: Option<State> = None;
        for case in cases {
            let mut entry = state.fork(self.analyzer, span)?;
            if let Some(previous) = fallthrough.take() {
                entry.join(&previous, self.analyzer, span)?;
            }
            let mut case_flow = self.block(&case.body, entry)?;
            if case.fall_through {
                fallthrough = case_flow.next.take();
            }
            flow.join(case_flow, self.analyzer, span)?;
        }
        join_paths(&mut flow.next, flow.broken.take(), self.analyzer, span)?;
        flow.rejoin(parent_uniform);
        Ok(flow)
    }

    /// A changed back-edge join permanently taints at least one header fact, bounding
    /// iteration by the number of variable and control-flow facts at the header.
    fn loop_flow(
        &mut self,
        mut header: State,
        body: &Block,
        continuing: &Block,
        break_if: Option<Handle<Expression>>,
        span: Span,
    ) -> Result<Flow, UniformityError> {
        let parent_uniform = header.uniform;
        loop {
            let body_state = header.fork(self.analyzer, span)?;
            let mut flow = self.block(body, body_state)?;
            let divergent_body = flow.divergent_exit();
            let mut to_continuing = flow.next.take();
            join_paths(
                &mut to_continuing,
                flow.continued.take(),
                self.analyzer,
                span,
            )?;
            if let Some(mut entry) = to_continuing {
                entry.uniform &= !divergent_body;
                flow.join(self.block(continuing, entry)?, self.analyzer, span)?;
            }
            let mut back_edge = flow.next.take();
            if let (Some(state), Some(condition)) = (&mut back_edge, break_if) {
                state.uniform &= self.value(condition) == Uniformity::Uniform;
                let exit = state.fork(self.analyzer, span)?;
                join_paths(&mut flow.broken, Some(exit), self.analyzer, span)?;
            }
            let divergent_exit = divergent_body || flow.divergent_exit();
            if let Some(mut back_edge) = back_edge {
                back_edge.uniform &= !divergent_exit;
                if header.join(&back_edge, self.analyzer, span)? {
                    continue;
                }
            }
            flow.next = flow.broken.take();
            flow.rejoin(parent_uniform);
            return Ok(flow);
        }
    }

    /// All function returns rejoin at the call site.
    fn call(
        &mut self,
        mut state: State,
        function: Handle<Function>,
        arguments: &[Handle<Expression>],
        result: Option<Handle<Expression>>,
        span: Span,
    ) -> Result<Flow, UniformityError> {
        let module = self.analyzer.module;
        let mut variables = Vec::new();
        let mut borrowed = Vec::new();
        let mut slots = HashMap::new();
        let arguments = arguments
            .iter()
            .zip(&module.functions[function].arguments)
            .map(|(&value, parameter)| {
                let pointee = module.types[parameter.ty]
                    .inner
                    .pointer_space()
                    .map(|_| match self.pointee(value) {
                        Pointee::Variable { slot, whole } => {
                            let index = *slots.entry(slot).or_insert_with(|| {
                                borrowed.push(slot);
                                variables.push(state.variables[slot]);
                                borrowed.len() - 1
                            });
                            Pointee::Variable { slot: index, whole }
                        }
                        pointee => pointee,
                    });
                Argument {
                    value: self.value(value),
                    pointee,
                    input: self.input_struct(value),
                }
            })
            .collect();
        let summary = self.analyzer.call(
            CallContext {
                function,
                uniform: state.uniform,
                arguments,
                variables,
            },
            span,
        )?;
        let next = summary.returned.map(|variables| {
            for (slot, value) in borrowed.into_iter().zip(variables) {
                state.variables[slot] = value;
            }
            if let Some(result) = result {
                self.values[result.index()] = summary.return_value;
            }
            state
        });
        Ok(Flow {
            next,
            ..Flow::default()
        })
    }

    fn pointee(&self, mut handle: Handle<Expression>) -> Pointee {
        let mut whole = true;
        loop {
            match self.function.expressions[handle] {
                Expression::Access { base, .. } | Expression::AccessIndex { base, .. } => {
                    whole = false;
                    handle = base;
                }
                Expression::LocalVariable(local) => {
                    return Pointee::Variable {
                        slot: self.local_start + local.index(),
                        whole,
                    };
                }
                Expression::GlobalVariable(global) => {
                    let space = self.analyzer.module.global_variables[global].space;
                    return Pointee::Untracked(global_memory_uniformity(space));
                }
                Expression::FunctionArgument(index) => {
                    return match self.arguments[index as usize].pointee {
                        Some(Pointee::Variable {
                            slot,
                            whole: argument_whole,
                        }) => Pointee::Variable {
                            slot,
                            whole: whole && argument_whole,
                        },
                        Some(pointee) => pointee,
                        None => Pointee::Untracked(Uniformity::NonUniform),
                    };
                }
                _ => return Pointee::Untracked(Uniformity::NonUniform),
            }
        }
    }

    fn value(&self, handle: Handle<Expression>) -> Uniformity {
        match self.function.expressions[handle] {
            Expression::FunctionArgument(index) => self.arguments[index as usize].value,
            Expression::AtomicResult { .. }
            | Expression::RayQueryProceedResult
            | Expression::SubgroupBallotResult
            | Expression::SubgroupOperationResult { .. } => Uniformity::NonUniform,
            _ => self.values[handle.index()],
        }
    }

    fn input_struct(&self, handle: Handle<Expression>) -> Option<Handle<naga::Type>> {
        match self.function.expressions[handle] {
            Expression::FunctionArgument(index) => self.arguments[index as usize].input,
            _ => None,
        }
    }

    fn operands(&self, handles: impl IntoIterator<Item = Handle<Expression>>) -> Uniformity {
        handles
            .into_iter()
            .fold(Uniformity::Uniform, |value, handle| {
                value.join(self.value(handle))
            })
    }

    fn emit(
        &self,
        handle: Handle<Expression>,
        state: &State,
    ) -> Result<Uniformity, UniformityError> {
        use Expression as E;
        let expressions = &self.function.expressions;
        let value = match expressions[handle] {
            E::Literal(_)
            | E::Constant(_)
            | E::Override(_)
            | E::ZeroValue(_)
            | E::LocalVariable(_)
            | E::GlobalVariable(_)
            | E::WorkGroupUniformLoadResult { .. } => Uniformity::Uniform,
            E::FunctionArgument(_)
            | E::CallResult(_)
            | E::AtomicResult { .. }
            | E::RayQueryProceedResult
            | E::SubgroupBallotResult
            | E::SubgroupOperationResult { .. } => self.value(handle),
            E::Compose { ref components, .. } => self.operands(components.iter().copied()),
            E::Access { base, index } => self.operands([base, index]),
            E::AccessIndex { base, index } => self.input_struct(base).map_or_else(
                || self.value(base),
                |ty| match &self.analyzer.module.types[ty].inner {
                    TypeInner::Struct { members, .. } => Uniformity::from_control(
                        is_workgroup_input(members[index as usize].binding.as_ref()),
                    ),
                    _ => unreachable!(),
                },
            ),
            E::Splat { value: base, .. }
            | E::Swizzle { vector: base, .. }
            | E::ArrayLength(base)
            | E::Unary { expr: base, .. }
            | E::Relational { argument: base, .. }
            | E::As { expr: base, .. }
            | E::Bitcast { expr: base, .. } => self.value(base),
            E::Binary { left, right, .. } => self.operands([left, right]),
            E::Select {
                condition,
                accept,
                reject,
            } => self.operands([condition, accept, reject]),
            E::Math {
                arg,
                arg1,
                arg2,
                arg3,
                ..
            } => self.operands([Some(arg), arg1, arg2, arg3].into_iter().flatten()),
            E::Load { pointer } => {
                let pointee = match self.pointee(pointer) {
                    Pointee::Variable { slot, .. } => state.variables[slot],
                    Pointee::Untracked(uniformity) => uniformity,
                };
                self.value(pointer).join(pointee)
            }
            E::Derivative { axis, ctrl, .. } => {
                if self.derivative_errors {
                    require_uniform_fragment(
                        state,
                        expressions.get_span(handle),
                        derivative(axis, ctrl),
                        HOIST,
                    )?;
                }
                Uniformity::NonUniform
            }
            E::ImageSample {
                image,
                sampler,
                coordinate,
                array_index,
                offset,
                level,
                depth_ref,
                ..
            } => {
                if matches!(level, SampleLevel::Auto | SampleLevel::Bias(_)) {
                    let (operation, remedy) = if depth_ref.is_some() {
                        (
                            "textureSampleCompare",
                            "Move it before the divergent branch or exit, or use textureSampleCompareLevel.",
                        )
                    } else if matches!(level, SampleLevel::Bias(_)) {
                        ("textureSampleBias", EXPLICIT_LEVEL)
                    } else {
                        ("textureSample", EXPLICIT_LEVEL)
                    };
                    if self.derivative_errors {
                        require_uniform_fragment(
                            state,
                            expressions.get_span(handle),
                            operation,
                            remedy,
                        )?;
                    }
                    return Ok(Uniformity::NonUniform);
                }
                let levels = match level {
                    SampleLevel::Auto | SampleLevel::Bias(_) | SampleLevel::Zero => [None, None],
                    SampleLevel::Exact(level) => [Some(level), None],
                    SampleLevel::Gradient { x, y } => [Some(x), Some(y)],
                };
                self.operands(
                    [image, sampler, coordinate].into_iter().chain(
                        [array_index, offset, depth_ref]
                            .into_iter()
                            .chain(levels)
                            .flatten(),
                    ),
                )
            }
            E::ImageLoad {
                image,
                coordinate,
                array_index,
                sample,
                level,
            } => {
                let ty = self.info[image].ty.inner_with(&self.analyzer.module.types);
                if matches!(ty, TypeInner::Image { class: ImageClass::Storage { access, .. }, .. }
                    if access.intersects(StorageAccess::STORE | StorageAccess::ATOMIC))
                {
                    Uniformity::NonUniform
                } else {
                    self.operands(
                        [Some(image), Some(coordinate), array_index, sample, level]
                            .into_iter()
                            .flatten(),
                    )
                }
            }
            E::ImageQuery { image, query } => {
                let level = match query {
                    ImageQuery::Size { level } => level,
                    ImageQuery::NumLevels | ImageQuery::NumLayers | ImageQuery::NumSamples => None,
                };
                self.operands([Some(image), level].into_iter().flatten())
            }
            E::RayQueryVertexPositions { .. }
            | E::RayQueryGetIntersection { .. }
            | E::HitObjectQuery { .. }
            | E::CooperativeLoad { .. }
            | E::CooperativeMultiplyAdd { .. } => Uniformity::NonUniform,
        };
        Ok(value)
    }
}

const HOIST: &str = "Move the operation before the divergent branch or exit.";
const EXPLICIT_LEVEL: &str =
    "Move it before the divergent branch or exit, or use textureSampleLevel or textureSampleGrad.";

fn require_uniform_fragment(
    state: &State,
    span: Span,
    operation: &'static str,
    remedy: &'static str,
) -> Result<(), UniformityError> {
    require_uniform_scope(state, span, "fragment", operation, remedy)
}

fn require_uniform_scope(
    state: &State,
    span: Span,
    scope: &'static str,
    operation: &'static str,
    remedy: &'static str,
) -> Result<(), UniformityError> {
    if state.uniform {
        Ok(())
    } else {
        Err(UniformityError {
            span,
            kind: ErrorKind::ControlFlow {
                scope,
                operation,
                remedy,
            },
        })
    }
}

fn derivative(axis: DerivativeAxis, control: DerivativeControl) -> &'static str {
    use DerivativeAxis::{Width, X, Y};
    use DerivativeControl::{Coarse, Fine, None};
    match (axis, control) {
        (X, None) => "dpdx",
        (X, Coarse) => "dpdxCoarse",
        (X, Fine) => "dpdxFine",
        (Y, None) => "dpdy",
        (Y, Coarse) => "dpdyCoarse",
        (Y, Fine) => "dpdyFine",
        (Width, None) => "fwidth",
        (Width, Coarse) => "fwidthCoarse",
        (Width, Fine) => "fwidthFine",
    }
}
