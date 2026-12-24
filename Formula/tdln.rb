class Tdln < Formula
  desc "Fast, resumable Telegram downloader, uploader and exporter"
  homepage "https://github.com/beautifulrem/tdl-next"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.4/tdln_MacOS_arm64.tar.gz"
      sha256 "c1ed117f949b01ca4b835e0a8262ba081abe9a74c9b2da3d11460faebe1aa43c"
    end
    on_intel do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.4/tdln_MacOS_64bit.tar.gz"
      sha256 "cf231914540b1f38b032d6edab7773ec63ffb7c5c728caec9b130a66e6eb6be5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.4/tdln_Linux_arm64.tar.gz"
      sha256 "c8510c35966b7779e539fc1e3216182e98614d1ac6ab8eef1a477636b016e211"
    end
    on_intel do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.4/tdln_Linux_64bit.tar.gz"
      sha256 "990f46f8e7bfbd156c7902e70496274698c3e407a22e5316d4d74bd0e28a9d60"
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
