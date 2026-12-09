pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Session(#[from] session::Error),
    #[error("unexpected Graph answer: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("refusing to follow a next link outside Graph")]
    ForeignNextLink,
    #[error("cannot decode a binary answer: {0}")]
    Decode(String),
    #[error("you are not a member of this chat")]
    NotAMember,
    #[error("cannot upload an empty file")]
    EmptyUpload,
    #[error("upload failed: {0}")]
    Upload(String),
    /// The file is in the drive, but the organization refused the share (`sharingFailed`)
    /// or nobody in the chat could be invited.
    #[error("sharing denied: {0}")]
    SharingDenied(String),
    #[error("download failed: {0}")]
    Download(String),
}

impl Error {
    /// The signed-in web app holds no token with this permission: signing in again does not
    /// change it, the app's own permissions decide.
    pub fn is_not_granted(&self) -> bool {
        matches!(self, Error::Session(session::Error::LoginRequired(detail)) if detail.contains("is not granted"))
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn a_missing_permission_is_told_apart_from_a_sign_in() {
        let missing = Error::Session(session::Error::LoginRequired(
            "the Teams web app is not granted https://graph.microsoft.com/Mail.Send".into(),
        ));
        assert!(missing.is_not_granted());
        assert!(
            !Error::Session(session::Error::LoginRequired("signed out".into())).is_not_granted()
        );
    }
}
