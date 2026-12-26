cask "rusty-teams" do
  version "0.12.1"
  sha256 "9789624389ed578dcf498bfa5493bb28bf776f3b17ab3b71b51115f5e4cd83ed"

  url "https://github.com/danieldaeschle/rusty-teams/releases/download/v#{version}/rusty-teams-#{version}-macos-arm64.zip"
  name "Rusty Teams"
  desc "Native Microsoft Teams chat client"
  homepage "https://rusty-teams.app/"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on arch: :arm64
  depends_on macos: :sonoma

  app "Rusty Teams.app"

  uninstall quit: [
    "app.rusty-teams.teams",
    "org.rusty-teams.teams",
  ]

  zap trash: [
        "~/.rusty-teams/answer",
        "~/Library/Application Support/autostart/rusty-teams*.desktop",
        "~/Library/Application Support/ms-teams-linux*",
        "~/Library/Application Support/rusty-teams-*",
        "~/Library/Application Support/RustyTeams*",
        "~/Library/Caches/ms-teams-linux*",
        "~/Library/Caches/RustyTeams*",
        "~/Library/LaunchAgents/app.rusty-teams.teams*.plist",
        "~/Library/Preferences/app.rusty-teams.teams.plist",
        "~/Library/Preferences/org.rusty-teams.teams.plist",
      ],
      rmdir: [
        "~/.rusty-teams",
        "~/Library/Application Support/autostart",
      ]
end
