//! LiveKit WakeWord v2 standard ONNX streaming contract, using Vox's native ORT.
use ort::{
    session::{Session, SessionInputValue},
    value::{DynValue, Outlet, Tensor, TensorElementType, TensorRef},
};

pub const CHUNK: usize = 1280;
const STATE: [(&str, &[i64]); 9] = [
    ("audio", &[1, 352]),
    ("sub0", &[1, 1, 40, 1]),
    ("sub1", &[1, 64, 20, 1]),
    ("sub2", &[1, 64, 10, 1]),
    ("k", &[4, 1, 4, 32, 36]),
    ("v", &[4, 1, 4, 32, 36]),
    ("conv", &[4, 1, 144, 14]),
    ("ctx", &[1, 15, 96]),
    ("step", &[1]),
];

#[derive(Debug, thiserror::Error)]
pub enum WakeWordError {
    #[error(transparent)]
    Ort(#[from] ort::Error),
    #[error("expected a LiveKit WakeWord v2 standard streaming ONNX model")]
    Contract,
    #[error("invalid wake word audio frame")]
    InvalidAudio,
    #[error("invalid wake word score")]
    InvalidScore,
}

fn matches(port: &Outlet, name: &str, shape: &[i64], element: TensorElementType) -> bool {
    port.name() == name
        && port.dtype().tensor_type() == Some(element)
        && port
            .dtype()
            .tensor_shape()
            .is_some_and(|dims| &dims[..] == shape)
}

fn validate(session: &Session) -> Result<(), WakeWordError> {
    use TensorElementType::{Float32, Int64};
    let (inputs, outputs) = (session.inputs(), session.outputs());
    if inputs.len() != STATE.len() + 1
        || outputs.len() != inputs.len()
        || !matches(&inputs[0], "chunk", &[1, CHUNK as i64], Float32)
        || !matches(&outputs[0], "score", &[1], Float32)
    {
        return Err(WakeWordError::Contract);
    }
    for (i, (name, shape)) in STATE.into_iter().enumerate() {
        let dtype = if name == "step" { Int64 } else { Float32 };
        if !matches(&inputs[i + 1], name, shape, dtype)
            || !matches(&outputs[i + 1], &format!("{name}_out"), shape, dtype)
        {
            return Err(WakeWordError::Contract);
        }
    }
    Ok(())
}

pub struct WakeWordModel {
    session: Session,
    warm: Vec<DynValue>,
    current: Vec<DynValue>,
}

impl WakeWordModel {
    pub fn new(bytes: &[u8]) -> Result<Self, WakeWordError> {
        let session = Session::builder()?
            .with_intra_threads(1)
            .map_err(ort::Error::from)?
            .commit_from_memory(bytes)?;
        validate(&session)?;
        let mut current = Vec::with_capacity(STATE.len());
        for (name, shape) in STATE {
            current.push(if name == "step" {
                Tensor::from_array(([1usize], vec![0i64]))?.into_dyn()
            } else {
                Tensor::from_array((shape, vec![0f32; shape.iter().product::<i64>() as usize]))?
                    .into_dyn()
            });
        }
        let mut model = Self {
            session,
            current,
            warm: Vec::new(),
        };
        // Match the upstream two seconds of silent context once, before capture.
        for _ in 0..25 {
            model.predict(&[0.; CHUNK])?;
        }
        model.warm = std::mem::take(&mut model.current);
        Ok(model)
    }

    pub fn reset(&mut self) {
        self.current.clear();
    }

    pub fn predict(&mut self, samples: &[f32]) -> Result<f32, WakeWordError> {
        if samples.len() != CHUNK || !samples.iter().all(|s| s.is_finite()) {
            return Err(WakeWordError::InvalidAudio);
        }
        let chunk = TensorRef::from_array_view(([1usize, CHUNK], samples))?;
        let state = if self.current.is_empty() {
            &self.warm
        } else {
            &self.current
        };
        // The fixed signature lets us borrow the previous outputs without copying state.
        let mut values = std::iter::once(SessionInputValue::from(chunk))
            .chain(state.iter().map(SessionInputValue::from));
        let inputs: [_; STATE.len() + 1] =
            std::array::from_fn(|_| values.next().expect("validated v2 input count"));
        let outputs = self.session.run(inputs)?;
        let score = outputs[0].try_extract_tensor::<f32>()?.1[0];
        if !(0.0..=1.0).contains(&score) {
            return Err(WakeWordError::InvalidScore);
        }
        self.current.clear();
        self.current
            .extend(outputs.into_iter().skip(1).map(|(_, value)| value));
        Ok(score)
    }
}
