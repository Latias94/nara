//! Fragment and compute control-flow checks for operations that require uniform execution.

use std::{collections::HashMap, error::Error, fmt};

use naga::{
    AddressSpace, Barrier, Binding, Block, BuiltIn, DerivativeAxis, DerivativeControl, Expression,
    Function, GatherMode, Handle, ImageClass, ImageQuery, Module, SampleLevel, ShaderStage, Span,
    Statement, StorageAccess, SwitchCase, TypeInner,
    diagnostic_filter::{FilterableTriggeringRule, Severity, StandardFilterableTriggeringRule},
    valid::{FunctionInfo, ModuleInfo},
};

/// A shader violated a uniformity requirement or exceeded the analysis limits.
#[derive(Debug)]
pub struct UniformityError {
    span: Span,
    kind: ErrorKind,
}

#[derive(Debug)]
enum ErrorKind {
    ControlFlow {
        scope: &'static str,
        operation: &'static str,
        remedy: &'static str,
    },
    Operand {
        operation: &'static str,
        operand: &'static str,
    },
    AnalysisLimit,
}

impl UniformityError {
    /// The operation's span in the WGSL supplied to Naga.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    const fn analysis_limit(span: Span) -> Self {
        Self {
            span,
            kind: ErrorKind::AnalysisLimit,
        }
    }
}

impl fmt::Display for UniformityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            ErrorKind::ControlFlow {
                scope,
                operation,
                remedy,
            } => {
                write!(
                    f,
                    "{operation} requires uniform {scope} control flow. {remedy}"
                )
            }
            ErrorKind::Operand { operation, operand } => {
                write!(f, "{operation} requires a uniform {operand} argument.")
            }
            ErrorKind::AnalysisLimit => f.write_str("shader uniformity analysis limit exceeded"),
        }
    }
}

impl Error for UniformityError {}

// Share a work budget across entry points and helpers, including cached call lookups and
// loop reanalysis. Bound the native stack separately across nested blocks and calls.
const MAX_ANALYSIS_WORK: usize = 262_144;
const MAX_ANALYSIS_DEPTH: usize = 128;

/// Checks fragment and compute entry points and all helpers using Naga's analysis of this module.
///
/// Uncalled helpers start with uniform arguments so they can be checked for violations
/// independent of their callers. Called helpers use the incoming control and value facts.
pub fn validate(module: &Module, info: &ModuleInfo) -> Result<(), UniformityError> {
    let mut analyzer = Analyzer {
        module,
        info,
        derivative_errors: derivative_filters(module),
        analyzed: vec![false; module.functions.len()],
        calls: HashMap::new(),
        work_remaining: MAX_ANALYSIS_WORK,
        depth: 0,
    };
    for (index, entry) in module.entry_points.iter().enumerate() {
        if matches!(entry.stage, ShaderStage::Fragment | ShaderStage::Compute) {
            let arguments = entry
                .function
                .arguments
                .iter()
                .map(|argument| {
                    let compute = entry.stage == ShaderStage::Compute;
                    let (uniform, input) = match &module.types[argument.ty].inner {
                        TypeInner::Struct { members, .. } if compute => (
                            members
                                .iter()
                                .all(|member| is_workgroup_input(member.binding.as_ref())),
                            Some(argument.ty),
                        ),
                        _ => (
                            compute && is_workgroup_input(argument.binding.as_ref()),
                            None,
                        ),
                    };
                    Argument {
                        value: Uniformity::from_control(uniform),
                        pointee: None,
                        input,
                    }
                })
                .collect::<Vec<_>>();
            analyzer.run(
                &entry.function,
                info.get_entry_point(index),
                &arguments,
                Vec::new(),
                true,
                entry
                    .function
                    .body
                    .span_iter()
                    .find_map(|(_, &span)| span.is_defined().then_some(span))
                    .unwrap_or_default(),
            )?;
        }
    }
    for (handle, function) in module.functions.iter() {
        if !analyzer.analyzed[handle.index()] {
            let mut variables = Vec::new();
            let arguments = function
                .arguments
                .iter()
                .map(|parameter| {
                    let pointee = module.types[parameter.ty]
                        .inner
                        .pointer_space()
                        .map(|space| {
                            if space == AddressSpace::Function {
                                let slot = variables.len();
                                variables.push(Uniformity::Uniform);
                                Pointee::Variable { slot, whole: true }
                            } else {
                                Pointee::Untracked(global_memory_uniformity(space))
                            }
                        });
                    Argument {
                        value: Uniformity::Uniform,
                        pointee,
                        input: None,
                    }
                })
                .collect();
            analyzer.call(
                CallContext {
                    function: handle,
                    uniform: true,
                    arguments,
                    variables,
                },
                module.functions.get_span(handle),
            )?;
        }
    }
    Ok(())
}

fn is_workgroup_input(binding: Option<&Binding>) -> bool {
    matches!(
        binding,
        Some(Binding::BuiltIn(
            BuiltIn::WorkGroupId | BuiltIn::NumWorkGroups
        ))
    )
}

fn derivative_filters(module: &Module) -> Vec<bool> {
    use FilterableTriggeringRule::Standard;
    use StandardFilterableTriggeringRule::DerivativeUniformity;

    // Naga records module and function filters in parent-before-child order. It rejects
    // diagnostic attributes on statements during WGSL parsing in this version.
    let mut errors = Vec::with_capacity(module.diagnostic_filters.len());
    for (_, node) in module.diagnostic_filters.iter() {
        errors.push(
            if node.inner.triggering_rule == Standard(DerivativeUniformity) {
                node.inner.new_severity == Severity::Error
            } else {
                node.parent.is_none_or(|parent| errors[parent.index()])
            },
        );
    }
    errors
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

struct State {
    variables: Vec<Uniformity>,
    uniform: bool,
}

impl State {
    fn fork(&self, analyzer: &mut Analyzer<'_>, span: Span) -> Result<Self, UniformityError> {
        analyzer.spend(self.variables.len(), span)?;
        Ok(Self {
            variables: self.variables.clone(),
            uniform: self.uniform,
        })
    }

    fn join(
        &mut self,
        other: &Self,
        analyzer: &mut Analyzer<'_>,
        span: Span,
    ) -> Result<bool, UniformityError> {
        analyzer.spend(self.variables.len(), span)?;
        let mut changed = self.uniform && !other.uniform;
        self.uniform &= other.uniform;
        for (value, &incoming) in self.variables.iter_mut().zip(&other.variables) {
            let joined = value.join(incoming);
            changed |= *value != joined;
            *value = joined;
        }
        Ok(changed)
    }
}

fn join_paths(
    target: &mut Option<State>,
    incoming: Option<State>,
    analyzer: &mut Analyzer<'_>,
    span: Span,
) -> Result<(), UniformityError> {
    if let Some(incoming) = incoming {
        if let Some(target) = target {
            target.join(&incoming, analyzer, span)?;
        } else {
            *target = Some(incoming);
        }
    }
    Ok(())
}

#[derive(Default)]
struct Flow {
    next: Option<State>,
    broken: Option<State>,
    continued: Option<State>,
    returned: Option<State>,
    return_value: Uniformity,
}

impl Flow {
    fn next(state: State) -> Self {
        Self {
            next: Some(state),
            ..Self::default()
        }
    }

    fn join(
        &mut self,
        other: Self,
        analyzer: &mut Analyzer<'_>,
        span: Span,
    ) -> Result<(), UniformityError> {
        join_paths(&mut self.next, other.next, analyzer, span)?;
        join_paths(&mut self.broken, other.broken, analyzer, span)?;
        join_paths(&mut self.continued, other.continued, analyzer, span)?;
        join_paths(&mut self.returned, other.returned, analyzer, span)?;
        self.return_value = self.return_value.join(other.return_value);
        Ok(())
    }

    fn divergent_exit(&self) -> bool {
        [&self.broken, &self.continued, &self.returned]
            .into_iter()
            .flatten()
            .any(|state| !state.uniform)
    }

    fn rejoin(&mut self, parent_uniform: bool) {
        let divergent_exit = self.divergent_exit();
        if let Some(next) = &mut self.next {
            next.uniform = parent_uniform && !divergent_exit;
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
    /// Entry-point struct whose individual builtin bindings are known.
    input: Option<Handle<naga::Type>>,
}

#[derive(Eq, Hash, PartialEq)]
struct CallContext {
    function: Handle<Function>,
    uniform: bool,
    arguments: Vec<Argument>,
    /// Incoming facts for borrowed function-local slots. `arguments` records aliases.
    variables: Vec<Uniformity>,
}

#[derive(Clone)]
struct CallSummary {
    /// Variable facts on paths that return to the caller.
    returned: Option<Vec<Uniformity>>,
    return_value: Uniformity,
}

struct Analyzer<'a> {
    module: &'a Module,
    info: &'a ModuleInfo,
    derivative_errors: Vec<bool>,
    analyzed: Vec<bool>,
    calls: HashMap<CallContext, CallSummary>,
    work_remaining: usize,
    depth: usize,
}

impl<'a> Analyzer<'a> {
    fn spend(&mut self, work: usize, span: Span) -> Result<(), UniformityError> {
        self.work_remaining = self
            .work_remaining
            .checked_sub(work)
            .ok_or_else(|| UniformityError::analysis_limit(span))?;
        Ok(())
    }

    /// Naga locals start with constant, override, or implicit zero initializers.
    /// Runtime initializers are `Store` statements at the declaration site.
    fn run(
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

    fn call(&mut self, context: CallContext, span: Span) -> Result<CallSummary, UniformityError> {
        let lookup_work = 1 + context.arguments.len() + context.variables.len();
        self.spend(lookup_work, span)?;
        if let Some(summary) = self.calls.get(&context).cloned() {
            self.spend(summary.returned.as_ref().map_or(0, Vec::len), span)?;
            return Ok(summary);
        }
        self.spend(context.variables.len(), span)?;
        let module = self.module;
        let handle = context.function;
        self.analyzed[handle.index()] = true;
        let summary = self.run(
            &module.functions[handle],
            &self.info[handle],
            &context.arguments,
            context.variables.clone(),
            context.uniform,
            module.functions.get_span(handle),
        )?;
        self.spend(
            lookup_work + summary.returned.as_ref().map_or(0, Vec::len),
            span,
        )?;
        self.calls.insert(context, summary.clone());
        Ok(summary)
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
                let operation = match *flags {
                    Barrier::WORK_GROUP => "workgroupBarrier",
                    Barrier::STORAGE => "storageBarrier",
                    Barrier::TEXTURE => "textureBarrier",
                    Barrier::SUB_GROUP => "subgroupBarrier",
                    _ => "a barrier",
                };
                require_uniform_scope(&state, span, "workgroup", operation, HOIST)?;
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
                require_uniform(&state, span, "subgroupBallot", HOIST)?;
            }
            Statement::SubgroupCollectiveOperation { .. } => {
                require_uniform(&state, span, "a subgroup operation", HOIST)?;
            }
            Statement::SubgroupGather { mode, .. } => {
                require_uniform(&state, span, "a subgroup operation", HOIST)?;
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
                if self.derivative_errors {
                    require_uniform(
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
                        require_uniform(state, expressions.get_span(handle), operation, remedy)?;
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
            | E::CooperativeLoad { .. }
            | E::CooperativeMultiplyAdd { .. } => Uniformity::NonUniform,
        };
        Ok(value)
    }
}

fn global_memory_uniformity(space: AddressSpace) -> Uniformity {
    Uniformity::from_control(match space {
        AddressSpace::Uniform | AddressSpace::Immediate => true,
        AddressSpace::Storage { access } => access == StorageAccess::LOAD,
        _ => false,
    })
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

#[cfg(test)]
#[path = "uniformity/tests.rs"]
mod tests;
