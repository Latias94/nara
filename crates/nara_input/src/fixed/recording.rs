use super::*;

/// A held action and its seat and context.
pub type RecordedHeldAction = (InputSeatId, ActionId, ActionContext, ActionValue);
/// A hold's completion fraction and its seat and context.
pub type RecordedActionProgress = (InputSeatId, ActionId, ActionContext, f32);

/// A resolved fixed-input snapshot. Scripted headless drivers can construct held values directly.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(all(feature = "serde", feature = "replay"), derive(serde::Serialize))]
pub struct RecordedActions {
    pub(crate) held: Vec<RecordedHeldAction>,
    pub(crate) edges: Vec<ActionEdge>,
    pub(crate) progress: Vec<RecordedActionProgress>,
    // When set, these end-of-tick values exclude relative motion and pulses from `held`.
    pub(crate) continuous: Option<Vec<RecordedHeldAction>>,
    pub(crate) buffer_discards: Vec<InputSeatId>,
}

#[cfg(all(feature = "serde", feature = "replay"))]
impl<'de> serde::Deserialize<'de> for RecordedActions {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename = "RecordedActions")]
        struct WireActions {
            #[serde(
                deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>"
            )]
            held: Vec<RecordedHeldAction>,
            #[serde(deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_EDGES>")]
            edges: Vec<ActionEdge>,
            #[serde(
                default,
                deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>"
            )]
            progress: Vec<RecordedActionProgress>,
            // When set, these end-of-tick values exclude relative motion and pulses from `held`.
            #[serde(default, deserialize_with = "deserialize_continuous")]
            continuous: Option<Vec<RecordedHeldAction>>,
            #[serde(
                default,
                deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_SEAT_ACTION_MAPS>"
            )]
            buffer_discards: Vec<InputSeatId>,
        }

        let WireActions {
            held,
            edges,
            progress,
            continuous,
            buffer_discards,
        } = WireActions::deserialize(d)?;
        let mut snapshot =
            Self::from_parts(held, edges, progress).map_err(serde::de::Error::custom)?;
        if let Some(values) = continuous {
            snapshot = snapshot
                .with_continuous(values)
                .map_err(serde::de::Error::custom)?;
        }
        snapshot
            .with_buffer_discards(buffer_discards)
            .map_err(serde::de::Error::custom)
    }
}
#[cfg(all(feature = "serde", feature = "replay"))]
fn deserialize_continuous<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<RecordedHeldAction>>, D::Error> {
    #[derive(serde::Deserialize)]
    struct Bounded(
        #[serde(deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>")]
        Vec<RecordedHeldAction>,
    );
    use serde::Deserialize;
    Ok(Option::<Bounded>::deserialize(deserializer)?.map(|values| values.0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedActionsError {
    InvalidSnapshot,
    WrongSeat(InputSeatId),
    DuplicateSeat(InputSeatId),
}

impl fmt::Display for RecordedActionsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSnapshot => {
                formatter.write_str("invalid fixed action values, keys, or counts")
            }
            Self::WrongSeat(seat) => write!(
                formatter,
                "snapshot contains input outside seat {}",
                seat.get()
            ),
            Self::DuplicateSeat(seat) => write!(formatter, "snapshot repeats seat {}", seat.get()),
        }
    }
}

impl Error for RecordedActionsError {}

pub(super) fn sort_actions<T>(rows: &mut [(InputSeatId, ActionId, ActionContext, T)]) {
    fn key<T>(
        r: &(InputSeatId, ActionId, ActionContext, T),
    ) -> crate::actions::RecordedActionKey<&ActionContext, &ActionId> {
        crate::actions::RecordedActionKey {
            seat: r.0,
            context: &r.2,
            action: &r.1,
        }
    }
    rows.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
}

impl RecordedActions {
    /// Constructs a validated snapshot. Held values and progress are ordered by seat, context, then action. Edges preserve the caller's order.
    pub fn from_parts(
        held: impl IntoIterator<Item = RecordedHeldAction>,
        edges: impl IntoIterator<Item = ActionEdge>,
        progress: impl IntoIterator<Item = RecordedActionProgress>,
    ) -> Result<Self, RecordedActionsError> {
        let mut snapshot = Self {
            held: held.into_iter().take(MAX_FIXED_HELD_ACTIONS + 1).collect(),
            edges: edges.into_iter().take(MAX_FIXED_EDGES + 1).collect(),
            progress: progress
                .into_iter()
                .take(MAX_FIXED_HELD_ACTIONS + 1)
                .collect(),
            ..Self::default()
        };
        for (_, _, _, value) in &mut snapshot.held {
            *value = value.canonicalized();
        }
        for edge in &mut snapshot.edges {
            edge.value = edge.value.canonicalized();
        }
        snapshot.validate()?;
        sort_actions(&mut snapshot.held);
        // Zero is the implicit baseline. Validate duplicate keys before omission.
        snapshot.progress.retain(|row| row.3 != 0.0);
        sort_actions(&mut snapshot.progress);
        Ok(snapshot)
    }

    pub fn held(&self) -> &[RecordedHeldAction] {
        &self.held
    }

    /// Values to carry into the next tick. Scripted snapshots retain all held values unless
    /// the caller supplies a separate continuous baseline with [`Self::with_continuous`].
    pub fn continuous(&self) -> &[RecordedHeldAction] {
        self.continuous.as_deref().unwrap_or(&self.held)
    }

    pub fn with_continuous(
        mut self,
        held: impl IntoIterator<Item = RecordedHeldAction>,
    ) -> Result<Self, RecordedActionsError> {
        let mut values: Vec<_> = held.into_iter().take(MAX_FIXED_HELD_ACTIONS + 1).collect();
        for (_, _, _, value) in &mut values {
            *value = value.canonicalized();
        }
        sort_actions(&mut values);
        self.continuous = (values != self.held).then_some(values);
        self.validate()?;
        Ok(self)
    }

    pub fn edges(&self) -> &[ActionEdge] {
        &self.edges
    }

    /// Seats whose buffered gameplay presses are cleared before this tick's new edges.
    pub fn with_buffer_discards(
        mut self,
        seats: impl IntoIterator<Item = InputSeatId>,
    ) -> Result<Self, RecordedActionsError> {
        self.buffer_discards = seats.into_iter().take(MAX_SEAT_ACTION_MAPS + 1).collect();
        self.validate()?;
        Ok(self)
    }

    pub fn buffer_discards(&self) -> &[InputSeatId] {
        &self.buffer_discards
    }

    pub fn progress(&self) -> &[RecordedActionProgress] {
        &self.progress
    }

    pub fn seats(&self) -> impl Iterator<Item = InputSeatId> + '_ {
        self.held
            .iter()
            .map(|entry| entry.0)
            .chain(self.continuous.iter().flatten().map(|entry| entry.0))
            .chain(self.edges.iter().map(|edge| edge.seat))
            .chain(self.progress.iter().map(|entry| entry.0))
            .chain(self.buffer_discards.iter().copied())
    }

    pub fn for_seat(&self, seat: InputSeatId) -> Self {
        let mut snapshot = Self {
            held: self
                .held
                .iter()
                .filter(|entry| entry.0 == seat)
                .cloned()
                .collect(),
            edges: self
                .edges
                .iter()
                .filter(|edge| edge.seat == seat)
                .cloned()
                .collect(),
            progress: self
                .progress
                .iter()
                .filter(|entry| entry.0 == seat)
                .cloned()
                .collect(),
            buffer_discards: self
                .buffer_discards
                .iter()
                .copied()
                .filter(|&id| id == seat)
                .collect(),
            ..Self::default()
        };
        if let Some(values) = &self.continuous {
            let values: Vec<_> = values
                .iter()
                .filter(|entry| entry.0 == seat)
                .cloned()
                .collect();
            snapshot.continuous = (values != snapshot.held).then_some(values);
        }
        snapshot
    }

    pub fn split_by_seat(&self) -> BTreeMap<InputSeatId, Self> {
        let mut seats = BTreeMap::<_, Self>::new();
        for entry in &self.held {
            seats.entry(entry.0).or_default().held.push(entry.clone());
        }
        for edge in &self.edges {
            seats.entry(edge.seat).or_default().edges.push(edge.clone());
        }
        for entry in &self.progress {
            seats
                .entry(entry.0)
                .or_default()
                .progress
                .push(entry.clone());
        }
        for &seat in &self.buffer_discards {
            seats.entry(seat).or_default().buffer_discards.push(seat);
        }
        if let Some(values) = &self.continuous {
            for entry in values {
                seats
                    .entry(entry.0)
                    .or_default()
                    .continuous
                    .get_or_insert_default()
                    .push(entry.clone());
            }
            for snapshot in seats.values_mut() {
                let values = snapshot.continuous.take().unwrap_or_default();
                snapshot.continuous = (values != snapshot.held).then_some(values);
            }
        }
        seats
    }

    /// Replaces a seat atomically. The replacement's edges stay in order at the first prior
    /// edge for that seat, or at the end if the seat produced no edges before replacement.
    pub fn replace_seat(
        &mut self,
        seat: InputSeatId,
        replacement: &Self,
    ) -> Result<(), RecordedActionsError> {
        if replacement.seats().any(|id| id != seat) {
            return Err(RecordedActionsError::WrongSeat(seat));
        }
        let offset = self
            .edges
            .iter()
            .position(|edge| edge.seat == seat)
            .unwrap_or(self.edges.len());
        let edges = self.edges[..offset]
            .iter()
            .chain(&replacement.edges)
            .chain(self.edges[offset..].iter().filter(|edge| edge.seat != seat));
        let mut next = Self::from_parts(
            self.held
                .iter()
                .filter(|entry| entry.0 != seat)
                .chain(&replacement.held)
                .cloned(),
            edges.cloned(),
            self.progress
                .iter()
                .filter(|entry| entry.0 != seat)
                .chain(&replacement.progress)
                .cloned(),
        )?
        .with_continuous(
            self.continuous()
                .iter()
                .filter(|entry| entry.0 != seat)
                .chain(replacement.continuous())
                .cloned(),
        )?;
        next.buffer_discards = self
            .buffer_discards
            .iter()
            .copied()
            .filter(|&id| id != seat)
            .chain(replacement.buffer_discards.iter().copied())
            .collect();
        next.buffer_discards.sort_unstable();
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Merges disjoint seat snapshots in ascending seat order, preserving each seat's edge order.
    /// At most [MAX_FIXED_EDGES] snapshots (including empty seats) can be merged.
    /// Each row category also shares a single tick's budget across all seats.
    pub fn merge_seats(
        seats: impl IntoIterator<Item = (InputSeatId, Self)>,
    ) -> Result<Self, RecordedActionsError> {
        let mut ordered = BTreeMap::new();
        let mut remaining = Self::ROW_LIMITS;
        for (index, (seat, snapshot)) in seats.into_iter().enumerate() {
            if index >= MAX_FIXED_EDGES {
                return Err(RecordedActionsError::InvalidSnapshot);
            }
            for (budget, count) in remaining.iter_mut().zip(snapshot.row_counts()) {
                *budget = budget
                    .checked_sub(count)
                    .ok_or(RecordedActionsError::InvalidSnapshot)?;
            }
            if snapshot.seats().any(|id| id != seat) {
                return Err(RecordedActionsError::WrongSeat(seat));
            }
            if ordered.insert(seat, snapshot).is_some() {
                return Err(RecordedActionsError::DuplicateSeat(seat));
            }
        }
        let mut merged = Self::from_parts(
            ordered
                .values()
                .flat_map(|snapshot| snapshot.held.iter().cloned()),
            ordered
                .values()
                .flat_map(|snapshot| snapshot.edges.iter().cloned()),
            ordered
                .values()
                .flat_map(|snapshot| snapshot.progress.iter().cloned()),
        )?
        .with_continuous(
            ordered
                .values()
                .flat_map(|snapshot| snapshot.continuous().iter().cloned()),
        )?;
        merged.buffer_discards = ordered
            .values()
            .flat_map(|snapshot| snapshot.buffer_discards.iter().copied())
            .collect();
        merged.validate()?;
        Ok(merged)
    }

    const ROW_LIMITS: [usize; 5] = [
        MAX_FIXED_HELD_ACTIONS,
        MAX_FIXED_EDGES,
        MAX_FIXED_HELD_ACTIONS,
        MAX_FIXED_HELD_ACTIONS,
        MAX_SEAT_ACTION_MAPS,
    ];

    fn row_counts(&self) -> [usize; 5] {
        [
            self.held.len(),
            self.edges.len(),
            self.progress.len(),
            self.continuous().len(),
            self.buffer_discards.len(),
        ]
    }

    pub(crate) fn within_limits(&self) -> bool {
        self.row_counts()
            .into_iter()
            .zip(Self::ROW_LIMITS)
            .all(|(count, limit)| count <= limit)
    }

    pub fn validate(&self) -> Result<(), RecordedActionsError> {
        let mut progress = BTreeSet::new();
        let valid = self.within_limits()
            && valid_held(&self.held)
            && self
                .continuous
                .as_ref()
                .is_none_or(|values| valid_held(values))
            && self.progress.iter().all(|(seat, action, context, value)| {
                (0.0..=1.0).contains(value) && progress.insert((*seat, action, context))
            })
            && self.edges.iter().all(|edge| valid_value(edge.value));
        if valid
            && self
                .buffer_discards
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        {
            Ok(())
        } else {
            Err(RecordedActionsError::InvalidSnapshot)
        }
    }
}

fn valid_held(values: &[RecordedHeldAction]) -> bool {
    let mut keys = BTreeSet::new();
    values.iter().all(|(seat, action, context, value)| {
        valid_value(*value) && keys.insert((*seat, action, context))
    })
}

pub(crate) fn valid_value(value: ActionValue) -> bool {
    match value {
        ActionValue::Axis2d(value) => {
            value.is_finite() && value.length_squared() <= 1.0 + 4.0 * f32::EPSILON
        }
        _ => true,
    }
}

/// Carries the last held values and hold progress into a tick whose input is unknown.
/// Edges describe changes on their original tick and are consumed only there.
pub fn predict_next_tick_input(previous: &RecordedActions) -> RecordedActions {
    RecordedActions {
        held: previous.continuous().to_vec(),
        progress: previous.progress.clone(),
        ..RecordedActions::default()
    }
}
