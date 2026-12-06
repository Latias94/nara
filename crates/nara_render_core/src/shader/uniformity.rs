//! Fragment control-flow checks for the operations that require uniform execution in WebGPU.

use std::{collections::HashMap, error::Error, fmt};

use naga::{
    AddressSpace, Block, DerivativeAxis, DerivativeControl, Expression, Function, Handle,
    ImageQuery, Module, SampleLevel, ShaderStage, Span, Statement, StorageAccess, SwitchCase,
};

/// An operation that requires uniform control flow could execute on only some fragments.
#[derive(Debug)]
pub struct UniformityError {
    span: Span,
    operation: &'static str,
    remedy: &'static str,
}

impl UniformityError {
    /// The operation's span in the WGSL supplied to Naga.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

impl fmt::Display for UniformityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} requires uniform fragment control flow. {}",
            self.operation, self.remedy
        )
    }
}

impl Error for UniformityError {}

/// Checks every fragment entry point and the helper contexts reachable from it.
///
/// The caller must first validate the module with Naga for well-formed expressions,
/// structured control flow, and an acyclic call graph.
pub fn validate(module: &Module) -> Result<(), UniformityError> {
    let mut private_count = 0;
    let private_slots = module
        .global_variables
        .iter()
        .map(|(_, global)| {
            (global.space == AddressSpace::Private).then(|| {
                let slot = private_count;
                private_count += 1;
                slot
            })
        })
        .collect();
    let mut analyzer = Analyzer {
        module,
        private_slots,
        private_count,
        calls: HashMap::new(),
    };
    for entry in &module.entry_points {
        if entry.stage == ShaderStage::Fragment {
            let arguments = vec![
                Argument {
                    value: Uniformity::NonUniform,
                    pointee: None,
                };
                entry.function.arguments.len()
            ];
            analyzer.run(
                &entry.function,
                &arguments,
                vec![Uniformity::Uniform; private_count],
                true,
            )?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
enum Uniformity {
    #[default]
    Uniform,
    NonUniform,
}

impl Uniformity {
    fn join(self, other: Self) -> Self {
        if other == Self::NonUniform {
            other
        } else {
            self
        }
    }

    fn from_control(uniform: bool) -> Self {
        if uniform {
            Self::Uniform
        } else {
            Self::NonUniform
        }
    }
}

#[derive(Clone)]
struct State {
    variables: Vec<Uniformity>,
    uniform: bool,
}

impl State {
    fn join(&mut self, other: &Self) -> bool {
        let mut changed = self.uniform && !other.uniform;
        self.uniform &= other.uniform;
        for (value, &incoming) in self.variables.iter_mut().zip(&other.variables) {
            let joined = value.join(incoming);
            changed |= *value != joined;
            *value = joined;
        }
        changed
    }
}

fn join_paths(target: &mut Option<State>, incoming: Option<State>) {
    if let Some(incoming) = incoming {
        if let Some(target) = target {
            target.join(&incoming);
        } else {
            *target = Some(incoming);
        }
    }
}

#[derive(Default)]
struct Flow {
    next: Option<State>,
    broken: Option<State>,
    continued: Option<State>,
    returned: Option<State>,
    return_value: Uniformity,
    killed: Option<bool>,
}

impl Flow {
    fn next(state: State) -> Self {
        Self {
            next: Some(state),
            ..Self::default()
        }
    }

    fn join(&mut self, other: Self) {
        join_paths(&mut self.next, other.next);
        join_paths(&mut self.broken, other.broken);
        join_paths(&mut self.continued, other.continued);
        join_paths(&mut self.returned, other.returned);
        self.return_value = self.return_value.join(other.return_value);
        if let Some(uniform) = other.killed {
            self.killed = Some(self.killed.unwrap_or(true) && uniform);
        }
    }

    fn divergent_exit(&self) -> bool {
        self.killed == Some(false)
            || [&self.broken, &self.continued, &self.returned]
                .into_iter()
                .flatten()
                .any(|state| !state.uniform)
    }

    fn rejoin_selection(
        &mut self,
        parent_uniform: bool,
        selector: Uniformity,
        divergent_exit: bool,
    ) {
        if let Some(next) = &mut self.next {
            if selector == Uniformity::NonUniform {
                next.uniform = parent_uniform;
            }
            next.uniform &= !divergent_exit;
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Pointee {
    Variable { slot: usize, whole: bool },
    Untracked(Uniformity),
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Argument {
    value: Uniformity,
    pointee: Option<Pointee>,
}

#[derive(Eq, Hash, PartialEq)]
struct CallContext {
    function: Handle<Function>,
    uniform: bool,
    arguments: Vec<Argument>,
    /// Incoming facts for private globals and mutable argument slots. `arguments` records aliases.
    variables: Vec<Uniformity>,
}

#[derive(Clone)]
struct CallSummary {
    /// Variable facts on paths that return to the caller, excluding paths that discard.
    returned: Option<Vec<Uniformity>>,
    return_value: Uniformity,
    killed: Option<bool>,
}

struct Analyzer<'a> {
    module: &'a Module,
    private_slots: Vec<Option<usize>>,
    private_count: usize,
    calls: HashMap<CallContext, CallSummary>,
}

impl<'a> Analyzer<'a> {
    /// Naga locals start with constant, override, or implicit zero initializers.
    /// Runtime initializers are `Store` statements at the declaration site.
    fn run(
        &mut self,
        function: &'a Function,
        arguments: &[Argument],
        mut variables: Vec<Uniformity>,
        uniform: bool,
    ) -> Result<CallSummary, UniformityError> {
        let local_start = variables.len();
        variables.resize(
            local_start + function.local_variables.len(),
            Uniformity::Uniform,
        );
        let mut frame = Frame {
            analyzer: self,
            function,
            arguments,
            local_start,
            values: vec![Uniformity::Uniform; function.expressions.len()],
        };
        let mut flow = frame.block(&function.body, State { variables, uniform })?;
        join_paths(&mut flow.returned, flow.next);
        Ok(CallSummary {
            returned: flow.returned.map(|mut state| {
                state.variables.truncate(local_start);
                state.variables
            }),
            return_value: flow.return_value,
            killed: flow.killed,
        })
    }

    fn call(&mut self, context: CallContext) -> Result<CallSummary, UniformityError> {
        if let Some(summary) = self.calls.get(&context) {
            return Ok(summary.clone());
        }
        let module = self.module;
        let summary = self.run(
            &module.functions[context.function],
            &context.arguments,
            context.variables.clone(),
            context.uniform,
        )?;
        self.calls.insert(context, summary.clone());
        Ok(summary)
    }
}

struct Frame<'a, 'context> {
    analyzer: &'context mut Analyzer<'a>,
    function: &'a Function,
    arguments: &'context [Argument],
    local_start: usize,
    /// Emissions dominate their uses and are evaluated again on each analysis iteration.
    values: Vec<Uniformity>,
}

impl Frame<'_, '_> {
    fn block(&mut self, block: &Block, state: State) -> Result<Flow, UniformityError> {
        let mut flow = Flow::next(state);
        for (statement, span) in block.span_iter() {
            let Some(state) = flow.next.take() else {
                break;
            };
            flow.join(self.statement(statement, *span, state)?);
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
                let mut flow = self.block(accept, state.clone())?;
                flow.join(self.block(reject, state)?);
                flow.rejoin_selection(parent_uniform, condition, flow.divergent_exit());
                return Ok(flow);
            }
            Statement::Switch { selector, cases } => {
                return self.switch(state, self.value(*selector), cases);
            }
            Statement::Loop {
                body,
                continuing,
                break_if,
            } => return self.loop_flow(state, body, continuing, *break_if),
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
            Statement::Kill => {
                return Ok(Flow {
                    killed: Some(state.uniform),
                    ..Flow::default()
                });
            }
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
            } => return self.call(state, *function, arguments, *result),
            Statement::ControlBarrier(_) | Statement::MemoryBarrier(_) => {
                require_uniform(&state, span, "a barrier", HOIST)?;
            }
            Statement::WorkGroupUniformLoad { .. } => {
                require_uniform(&state, span, "workgroupUniformLoad", HOIST)?;
            }
            Statement::SubgroupBallot { .. } => {
                require_uniform(&state, span, "subgroupBallot", HOIST)?;
            }
            Statement::SubgroupCollectiveOperation { .. } | Statement::SubgroupGather { .. } => {
                require_uniform(&state, span, "a subgroup operation", HOIST)?;
            }
            Statement::ImageStore { .. }
            | Statement::Atomic { .. }
            | Statement::ImageAtomic { .. }
            | Statement::RayQuery { .. }
            | Statement::RayPipelineFunction(_)
            | Statement::CooperativeStore { .. } => {}
        }
        Ok(Flow::next(state))
    }

    fn switch(
        &mut self,
        mut state: State,
        selector: Uniformity,
        cases: &[SwitchCase],
    ) -> Result<Flow, UniformityError> {
        let parent_uniform = state.uniform;
        state.uniform &= selector == Uniformity::Uniform;
        let mut flow = Flow::default();
        let mut fallthrough: Option<State> = None;
        for case in cases {
            let mut entry = state.clone();
            if let Some(previous) = fallthrough.take() {
                entry.join(&previous);
            }
            let mut case_flow = self.block(&case.body, entry)?;
            if case.fall_through {
                fallthrough = case_flow.next.take();
            }
            flow.join(case_flow);
        }
        let divergent_exit = flow.divergent_exit();
        join_paths(&mut flow.next, flow.broken.take());
        flow.rejoin_selection(parent_uniform, selector, divergent_exit);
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
    ) -> Result<Flow, UniformityError> {
        loop {
            let mut flow = self.block(body, header.clone())?;
            let divergent_body = flow.divergent_exit();
            let mut to_continuing = flow.next.take();
            join_paths(&mut to_continuing, flow.continued.take());
            if let Some(mut entry) = to_continuing {
                entry.uniform &= !divergent_body;
                flow.join(self.block(continuing, entry)?);
            }
            let mut back_edge = flow.next.take();
            if let (Some(state), Some(condition)) = (&mut back_edge, break_if) {
                state.uniform &= self.value(condition) == Uniformity::Uniform;
                join_paths(&mut flow.broken, Some(state.clone()));
            }
            let divergent_exit = divergent_body || flow.divergent_exit();
            if let Some(mut back_edge) = back_edge {
                back_edge.uniform &= !divergent_exit;
                if header.join(&back_edge) {
                    continue;
                }
            }
            flow.next = flow.broken.take();
            if let Some(next) = &mut flow.next {
                next.uniform &= !divergent_exit;
            }
            return Ok(flow);
        }
    }

    /// Returns rejoin at the caller, but a divergent discard removes fragment invocations.
    fn call(
        &mut self,
        mut state: State,
        function: Handle<Function>,
        arguments: &[Handle<Expression>],
        result: Option<Handle<Expression>>,
    ) -> Result<Flow, UniformityError> {
        let module = self.analyzer.module;
        let private_count = self.analyzer.private_count;
        let mut variables = state.variables[..private_count].to_vec();
        let mut borrowed = Vec::new();
        let arguments = arguments
            .iter()
            .zip(&module.functions[function].arguments)
            .map(|(&value, parameter)| {
                let pointee = module.types[parameter.ty]
                    .inner
                    .pointer_space()
                    .map(|_| match self.pointee(value) {
                        Pointee::Variable { slot, whole } if slot >= private_count => {
                            let index = borrowed
                                .iter()
                                .position(|&previous| previous == slot)
                                .unwrap_or_else(|| {
                                    borrowed.push(slot);
                                    variables.push(state.variables[slot]);
                                    borrowed.len() - 1
                                });
                            Pointee::Variable {
                                slot: private_count + index,
                                whole,
                            }
                        }
                        pointee => pointee,
                    });
                Argument {
                    value: self.value(value),
                    pointee,
                }
            })
            .collect();
        let summary = self.analyzer.call(CallContext {
            function,
            uniform: state.uniform,
            arguments,
            variables,
        })?;
        let next = summary.returned.map(|variables| {
            state.variables[..private_count].copy_from_slice(&variables[..private_count]);
            for (slot, value) in borrowed
                .into_iter()
                .zip(variables.into_iter().skip(private_count))
            {
                state.variables[slot] = value;
            }
            if let Some(result) = result {
                self.values[result.index()] = summary.return_value;
            }
            state.uniform &= summary.killed != Some(false);
            state
        });
        Ok(Flow {
            next,
            killed: summary.killed,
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
                    if let Some(slot) = self.analyzer.private_slots[global.index()] {
                        return Pointee::Variable { slot, whole };
                    }
                    let uniform = match self.analyzer.module.global_variables[global].space {
                        AddressSpace::Uniform | AddressSpace::Immediate => true,
                        AddressSpace::Storage { access } => access == StorageAccess::LOAD,
                        _ => false,
                    };
                    return Pointee::Untracked(Uniformity::from_control(uniform));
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
            E::AccessIndex { base, .. }
            | E::Splat { value: base, .. }
            | E::Swizzle { vector: base, .. }
            | E::ArrayLength(base)
            | E::Unary { expr: base, .. }
            | E::Relational { argument: base, .. }
            | E::As { expr: base, .. } => self.value(base),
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
                require_uniform(
                    state,
                    expressions.get_span(handle),
                    derivative(axis, ctrl),
                    HOIST,
                )?;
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
                    require_uniform(state, expressions.get_span(handle), operation, remedy)?;
                }
                let levels = match level {
                    SampleLevel::Auto | SampleLevel::Zero => [None, None],
                    SampleLevel::Exact(level) | SampleLevel::Bias(level) => [Some(level), None],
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
            } => self.operands(
                [Some(image), Some(coordinate), array_index, sample, level]
                    .into_iter()
                    .flatten(),
            ),
            E::ImageQuery { image, query } => {
                let level = match query {
                    ImageQuery::Size { level } => level,
                    ImageQuery::NumLevels | ImageQuery::NumLayers | ImageQuery::NumSamples => None,
                };
                self.operands([Some(image), level].into_iter().flatten())
            }
            E::RayQueryVertexPositions { .. }
            | E::RayQueryGetIntersection { .. }
            | E::CooperativeLoad { .. }
            | E::CooperativeMultiplyAdd { .. } => Uniformity::NonUniform,
        };
        Ok(value)
    }
}

const HOIST: &str = "Move the operation before the divergent branch or exit.";
const EXPLICIT_LEVEL: &str =
    "Move it before the divergent branch or exit, or use textureSampleLevel or textureSampleGrad.";

fn require_uniform(
    state: &State,
    span: Span,
    operation: &'static str,
    remedy: &'static str,
) -> Result<(), UniformityError> {
    if state.uniform {
        Ok(())
    } else {
        Err(UniformityError {
            span,
            operation,
            remedy,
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

#[cfg(test)]
#[path = "uniformity/tests.rs"]
mod tests;
