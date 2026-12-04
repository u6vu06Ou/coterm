use crate::InvokeName;
use crate::dto::{Conversation, CreateConversationInput, CreateProjectInput, Project};

/// Compile-time association between an invoke name, input DTO, and output DTO.
///
/// Scalar Electron arguments are wrapped by the TypeScript adapter into the
/// declared input shape. Commands return their output directly or reject with
/// [`crate::ErrorEnvelope`].
pub trait InvokeContract {
    const NAME: InvokeName;
    type Input;
    type Output;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CreateProject;

impl InvokeContract for CreateProject {
    const NAME: InvokeName = InvokeName::new("projects:create");
    type Input = CreateProjectInput;
    type Output = Project;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CreateConversation;

impl InvokeContract for CreateConversation {
    const NAME: InvokeName = InvokeName::new("conversations:create");
    type Input = CreateConversationInput;
    type Output = Conversation;
}
