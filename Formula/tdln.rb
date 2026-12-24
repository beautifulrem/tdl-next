class Tdln < Formula
  desc "Fast, resumable Telegram downloader, uploader and exporter"
  homepage "https://github.com/beautifulrem/tdl-next"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.5/tdln_MacOS_arm64.tar.gz"
      sha256 "665bc690527b6538b645adb8b2b5d2be096dcfec91328c2c68ef7203776e6b5c"
    end
    on_intel do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.5/tdln_MacOS_64bit.tar.gz"
      sha256 "c50cb639a572623612e04e3eb423d525a3166db8e52172e497194119e760cd7f"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.5/tdln_Linux_arm64.tar.gz"
      sha256 "61290c836ca3c12ae929ce8bc615ecbd2c40f95ac23ccd0025173055af04f33b"
    end
    on_intel do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.5/tdln_Linux_64bit.tar.gz"
      sha256 "cfc1f0f6dab7d70ff901e9b2dcc20ebca142fe9abbd26cc4309b12dfc57ea0d5"
    end
  end

  def install
    bin.install "tdln"
    generate_completions_from_executable(bin/"tdln", "completion")
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/tdln version")
  end
end
