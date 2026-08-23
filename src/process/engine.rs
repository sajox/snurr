mod execute_handler;

use crate::{
    IntermediateEvent, Process,
    api::{Exclusive, Inclusive, Task},
    bpmn::{Activity, ActivityType, Bpmn, Event, EventType, Gateway, GatewayType, Symbol},
    diagram::{Outputs, ProcessData},
    process::{DiagramError, RuntimeError},
};
use execute_handler::ExecuteHandler;
use log::{debug, warn};
use std::{borrow::Cow, fmt::Display};

type Tokens<'a> = Cow<'a, [usize]>;

#[derive(Debug)]
enum Return<'a> {
    #[cfg(feature = "parallel")]
    Terminated,
    Continue(usize),
    Fork(Tokens<'a>),
    Join(&'a Gateway),
    End(&'a Event),
}

macro_rules! maybe_fork {
    ($outputs:expr, $ty:expr) => {
        if $outputs.len() <= 1 {
            $outputs
                .first()
                .ok_or_else(|| DiagramError::MissingOutput($ty.to_string()))?
        } else {
            return Ok(Return::Fork(Cow::Borrowed($outputs.ids())));
        }
    };
}

impl<T> Process<T> {
    pub(super) fn execute<'a>(
        &'a self,
        input: ExecuteInput<'a, T>,
    ) -> Result<&'a Event, RuntimeError>
    where
        T: Send + Sync,
    {
        let mut last_visited_end = None;
        let mut handler = ExecuteHandler::new(input.process.start());
        let mut active_tokens = vec![];
        loop {
            handler.swap(&mut active_tokens);
            if active_tokens.is_empty() {
                return last_visited_end.ok_or(DiagramError::MissingEndEvent.into());
            }

            let flows_iter = {
                #[cfg(feature = "parallel")]
                {
                    use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
                    use std::sync::atomic::AtomicBool;

                    let terminated = AtomicBool::new(false);
                    let results: Vec<_> = active_tokens
                        .par_iter()
                        .map(|token| self.flow_loop(*token, &input, &terminated))
                        .collect::<Vec<_>>();
                    results.into_iter()
                }
                #[cfg(not(feature = "parallel"))]
                self.flow_alternator(&active_tokens, &input).into_iter()
            };

            for flow_result in flows_iter.rev() {
                match flow_result? {
                    Return::Join(gateway) => handler.consume_token(Some(gateway)),
                    Return::End(event) => {
                        match event {
                            // A subprocess end event, terminate early if a boundary (interrupting) or terminate event
                            Event {
                                event_type: EventType::End,
                                symbol:
                                    Symbol::Cancel
                                    | Symbol::Error
                                    | Symbol::Escalation
                                    | Symbol::Signal
                                    | Symbol::Terminate,
                                ..
                            } if input.is_subprocess => return Ok(event),

                            // Regular process
                            Event {
                                event_type: EventType::End,
                                symbol: Symbol::Terminate,
                                ..
                            } => return Ok(event),
                            _ => {
                                last_visited_end.replace(event);
                                handler.consume_token(None);
                            }
                        }
                    }
                    Return::Fork(item) => handler.pending_fork(item),
                    _ => {}
                }

                // Check if all inputs have been merged for a gateway, then proceed with its outputs.
                if let Some(
                    gateway @ Gateway {
                        gateway_type,
                        outputs,
                        ..
                    },
                ) = handler.tokens_consumed()?
                {
                    match gateway_type {
                        GatewayType::Parallel | GatewayType::Inclusive if outputs.len() == 1 => {
                            handler.immediate(Cow::Borrowed(outputs.ids()));
                        }
                        GatewayType::Parallel => {
                            handler.pending_fork(Cow::Borrowed(outputs.ids()));
                        }
                        GatewayType::Inclusive => {
                            handler.pending_fork(self.handle_inclusive_gateway(&input, gateway)?);
                        }
                        _ => {}
                    }
                }
            }
            handler.commit();
        }
    }

    #[cfg(feature = "parallel")]
    fn flow_loop<'a>(
        &'a self,
        mut current_id: usize,
        input: &ExecuteInput<'a, T>,
        terminated: &std::sync::atomic::AtomicBool,
    ) -> Result<Return<'a>, RuntimeError>
    where
        T: Send + Sync,
    {
        loop {
            if terminated.load(std::sync::atomic::Ordering::Relaxed) {
                log::trace!("Termination confirmed `{:?}`", std::thread::current().id());
                return Ok(Return::Terminated);
            }

            match self.flow(current_id, input) {
                Ok(Return::Continue(value)) => current_id = value,
                end @ Ok(Return::End(Event {
                    event_type: EventType::End,
                    symbol: Symbol::Terminate,
                    ..
                })) => {
                    log::trace!("Termination occured `{:?}`", std::thread::current().id());
                    terminated.store(true, std::sync::atomic::Ordering::Relaxed);
                    return end;
                }
                other => return other,
            }
        }
    }

    // Only used in single thread mode to alternate work
    #[cfg(not(feature = "parallel"))]
    fn flow_alternator<'a: 'b, 'b>(
        &'a self,
        tokens: &[usize],
        input: &ExecuteInput<'a, T>,
    ) -> Vec<Result<Return<'a>, RuntimeError>>
    where
        T: Send + Sync,
    {
        // Resize the result vec to tokens.len() and init with None
        let mut result = Vec::new();
        result.resize_with(tokens.len(), || None);

        // Add the result to the corresponding index, as the engine requires it.
        let mut queue = std::collections::VecDeque::from_iter(tokens.iter().cloned().enumerate());
        while let Some((index, token)) = queue.pop_front() {
            match self.flow(token, input) {
                Ok(Return::Continue(value)) => queue.push_back((index, value)),
                end @ Ok(Return::End(Event {
                    event_type: EventType::End,
                    symbol: Symbol::Terminate,
                    ..
                })) => {
                    result[index] = Some(end);
                    break;
                }
                other => result[index] = Some(other),
            }
        }
        result.into_iter().flatten().collect()
    }

    // One step forward for selected flow
    fn flow<'a>(
        &'a self,
        mut current_id: usize,
        input: &ExecuteInput<'a, T>,
    ) -> Result<Return<'a>, RuntimeError>
    where
        T: Send + Sync,
    {
        current_id = *match input.process.get(current_id).ok_or_else(|| {
            RuntimeError::Engine(format!(
                "could not fetch bpmn data with index {}",
                current_id
            ))
        })? {
            Bpmn::Event(
                event @ Event {
                    event_type,
                    symbol,
                    id,
                    name,
                    outputs,
                    ..
                },
            ) => {
                debug!("{event}");
                match event_type {
                    EventType::Start | EventType::Boundary => {
                        maybe_fork!(outputs, event)
                    }
                    EventType::IntermediateCatch => {
                        if !matches!(symbol, Symbol::Link)
                            && let Some(index) = self.intermediate_catch_callback
                        {
                            self.handler
                                .run_end_or_intermediate(
                                    index,
                                    input.data,
                                    name.as_deref(),
                                    *symbol,
                                )?
                                .map_err(RuntimeError::Panic)?;
                        }

                        maybe_fork!(outputs, event)
                    }
                    EventType::IntermediateThrow => match (name.as_ref(), symbol) {
                        (Some(name), Symbol::Link) => {
                            input.process.events.catch_event_link(name)?
                        }
                        (None, Symbol::Link) => Err(
                            DiagramError::MissingIntermediateThrowEventName(id.bpmn().into()),
                        )?,
                        _ => {
                            if let Some(index) = self.intermediate_throw_callback {
                                self.handler
                                    .run_end_or_intermediate(
                                        index,
                                        input.data,
                                        name.as_deref(),
                                        *symbol,
                                    )?
                                    .map_err(RuntimeError::Panic)?;
                            }
                            maybe_fork!(outputs, event)
                        }
                    },
                    EventType::End => {
                        if !matches!(symbol, Symbol::None)
                            && let Some(index) = self.end_callback
                        {
                            self.handler
                                .run_end_or_intermediate(
                                    index,
                                    input.data,
                                    name.as_deref(),
                                    *symbol,
                                )?
                                .map_err(RuntimeError::Panic)?;
                        }

                        return Ok(Return::End(event));
                    }
                }
            }
            Bpmn::Activity(
                activity @ Activity {
                    activity_type,
                    id,
                    func_idx,
                    data_index,
                    outputs,
                    ..
                },
            ) => {
                debug!("{activity}");
                match activity_type {
                    ActivityType::Task
                    | ActivityType::ScriptTask
                    | ActivityType::UserTask
                    | ActivityType::ServiceTask
                    | ActivityType::CallActivity
                    | ActivityType::ReceiveTask
                    | ActivityType::SendTask
                    | ActivityType::ManualTask
                    | ActivityType::BusinessRuleTask => {
                        match func_idx
                            .map(|index| self.handler.run_task(index, input.data))
                            .ok_or_else(|| {
                                RuntimeError::Engine(format!("missing function {:?}", activity))
                            })?? {
                            Task::Boundary(name, symbol) => input
                                .process
                                .events
                                .boundary(id, symbol, name.as_deref())
                                .ok_or_else(|| {
                                    DiagramError::MissingBoundary(
                                        format!("({name:?},{symbol})"),
                                        activity.to_string(),
                                    )
                                })?,
                            Task::Default => maybe_fork!(outputs, activity),
                            Task::Panic(e) => Err(RuntimeError::Panic(e))?,
                        }
                    }
                    ActivityType::SubProcess => {
                        let subprocess = match data_index {
                            Some(index) => self.diagram.get_process(*index)?,
                            _ => Err(RuntimeError::Engine(format!(
                                "missing subprocess index {:?}",
                                activity
                            )))?,
                        };

                        if let Event {
                            event_type: EventType::End,
                            symbol:
                                symbol @ (Symbol::Cancel
                                | Symbol::Error
                                | Symbol::Escalation
                                | Symbol::Signal),

                            name,
                            ..
                        } = self.execute(ExecuteInput::new(subprocess, true, input.data))?
                        {
                            // Jump to boundary
                            input
                                .process
                                .events
                                .boundary(id, *symbol, name.as_deref())
                                .ok_or_else(|| {
                                    DiagramError::MissingBoundary(
                                        symbol.to_string(),
                                        activity.to_string(),
                                    )
                                })?
                        } else {
                            // Continue from subprocess
                            maybe_fork!(outputs, activity)
                        }
                    }
                }
            }
            Bpmn::Gateway(
                gateway @ Gateway {
                    gateway_type,
                    func_idx,
                    outputs,
                    inputs,
                    ..
                },
            ) => {
                debug!("{gateway}");
                match gateway_type {
                    _ if outputs.len() == 0 => Err(DiagramError::MissingOutput(format!(
                        "{} has no outputs",
                        gateway
                    )))?,
                    // Handle 1 to 1, probably a temporary design or mistake
                    _ if outputs.len() == 1 && *inputs == 1 => outputs.first().unwrap(),
                    GatewayType::Exclusive if outputs.len() == 1 => outputs.first().unwrap(),
                    GatewayType::Exclusive => {
                        match func_idx
                            .map(|index| self.handler.run_exclusive(index, input.data))
                            .ok_or_else(|| {
                                RuntimeError::Engine(format!("missing function {:?}", gateway))
                            })?? {
                            Exclusive::Flow(value) => input.find_flow(&value, outputs, gateway)?,
                            Exclusive::Default => gateway.default_path()?,
                            Exclusive::Panic(e) => Err(RuntimeError::Panic(e))?,
                        }
                    }
                    // Handle a regular Join or a JoinFork. In both cases, we need to wait for all tokens.
                    GatewayType::Parallel | GatewayType::Inclusive if *inputs > 1 => {
                        return Ok(Return::Join(gateway));
                    }
                    GatewayType::Parallel => {
                        return Ok(Return::Fork(Cow::Borrowed(outputs.ids())));
                    }
                    GatewayType::Inclusive => {
                        return Ok(Return::Fork(self.handle_inclusive_gateway(input, gateway)?));
                    }
                    GatewayType::EventBased => {
                        match func_idx
                            .map(|index| self.handler.run_eventbased(index, input.data))
                            .ok_or_else(|| {
                                RuntimeError::Engine(format!("missing function {:?}", gateway))
                            })?? {
                            IntermediateEvent::Catch(name, symbol) => input
                                .process
                                .find_by_intermediate_event(&name, symbol, outputs)
                                .ok_or_else(|| {
                                    DiagramError::MissingIntermediateEvent(
                                        gateway.to_string(),
                                        format!("({name},{symbol})"),
                                    )
                                })?,
                            IntermediateEvent::Panic(e) => Err(RuntimeError::Panic(e))?,
                        }
                    }
                }
            }
            Bpmn::SequenceFlow {
                id,
                name,
                target_ref,
                ..
            } => {
                debug!("SequenceFlow `{}`", name.as_deref().unwrap_or(id.bpmn()));
                target_ref.local()
            }
        };
        Ok(Return::Continue(current_id))
    }

    fn handle_inclusive_gateway<'a>(
        &'a self,
        input: &ExecuteInput<'a, T>,
        gateway @ Gateway {
            func_idx, outputs, ..
        }: &'a Gateway,
    ) -> Result<Tokens<'a>, RuntimeError> {
        let value = match func_idx
            .map(|index| self.handler.run_inclusive(index, input.data))
            .ok_or_else(|| RuntimeError::Engine(format!("missing function {:?}", gateway)))??
        {
            Inclusive::Flow(value) => input.find_flow(&value, outputs, gateway)?,
            Inclusive::Fork(mut values) => match values.as_slice() {
                [] => gateway.default_path()?,
                [value] => input.find_flow(value, outputs, gateway)?,
                [..] => {
                    let len_before_dedup = values.len();
                    values.sort();
                    values.dedup();

                    if len_before_dedup != values.len() {
                        warn!("{gateway} used flow(s) multiple times. Discarded the duplicates.");
                    }

                    let result = values
                        .into_iter()
                        .map(|value| input.find_flow(&value, outputs, gateway).copied())
                        .collect::<Result<Vec<usize>, _>>();
                    return Ok(Cow::Owned(result?));
                }
            },
            Inclusive::Default => gateway.default_path()?,
            Inclusive::Panic(e) => Err(RuntimeError::Panic(e))?,
        };
        Ok(Cow::Owned(vec![*value]))
    }
}

// Data for the execution engine.
pub(super) struct ExecuteInput<'a, T> {
    process: &'a ProcessData,
    is_subprocess: bool,
    data: &'a T,
}

impl<'a, T> ExecuteInput<'a, T> {
    pub(super) fn new(process: &'a ProcessData, is_subprocess: bool, data: &'a T) -> Self {
        Self {
            process,
            is_subprocess,
            data,
        }
    }

    fn find_flow(
        &self,
        search: &str,
        outputs: &'a Outputs,
        message: impl Display,
    ) -> Result<&'a usize, RuntimeError> {
        Ok(self
            .process
            .find_by_name_or_id(search, outputs)
            .ok_or_else(|| {
                DiagramError::MissingOutput(format!("{} has no output `{search}`", message))
            })?)
    }
}
