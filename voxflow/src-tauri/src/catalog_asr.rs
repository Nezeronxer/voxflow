//! Дополнительные локальные модели. Одна сессия на выбранную модель.
use crate::{engine::LocalStt, models, settings::Settings};
use anyhow::{Context, Result};
use transcribe_cpp::{Model, RunOptions, Session, SessionOptions};

pub struct Recognizer {
    pub name: String,
    language: String,
    threads: u32,
    session: Session,
    options: RunOptions,
}

fn init_backends() -> Result<(), String> {
    // В AppImage linuxdeploy может перенести libtranscribe, но модули остаются в ресурсах.
    #[cfg(target_os = "linux")]
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .map(|bin| bin.join("../lib/VoxFlow/resources/asr-linux"))
        })
        .filter(|dir| dir.is_dir())
    {
        return transcribe_cpp::init_backends(dir).map_err(|e| e.to_string());
    }
    transcribe_cpp::init_backends_default().map_err(|e| e.to_string())
}

impl Recognizer {
    pub fn matches(&self, s: &Settings) -> bool {
        self.name == s.local_asr_model
            && self.language == s.language
            && self.threads == s.effective_threads()
    }

    // На короткой русской фразе двуязычная GigaAM v4 иногда возвращает
    // латинскую транслитерацию даже с подсказкой ru. Проверяем только этот случай.
    pub fn check_short_phrase(
        &self,
        samples: &[f32],
        text: String,
        russian: impl FnOnce(&[f32]) -> Option<String>,
    ) -> String {
        if self.name == "gigaam-v4-e2e-rnnt"
            && self.language != "en"
            && samples.len() <= 3 * 16000
            && crate::engine::parakeet_auto_final_trusted(&text)
        {
            if let Some(ru) = russian(samples) {
                if crate::engine::cyrillic_word_count(&ru) >= 2
                    && crate::parakeet::is_mostly_cyrillic(&ru)
                {
                    return ru;
                }
            }
        }
        text
    }

    pub fn load(s: &Settings) -> Result<Self> {
        let path = models::selected_file(&s.local_asr_model, &s.language)?;
        // Выбор подходящего CPU-модуля делается один раз до первой сессии.
        static BACKENDS: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        BACKENDS
            .get_or_init(init_backends)
            .as_ref()
            .map_err(|e| anyhow::anyhow!("Не удалось запустить движок распознавания: {e}"))?;
        let model = Model::load(path).context("Не удалось открыть модель распознавания")?;
        let session = model.session_with(&SessionOptions {
            n_threads: s.effective_threads() as i32,
            ..Default::default()
        })?;
        let options = RunOptions {
            language: (s.language != "auto").then(|| s.language.clone()),
            ..Default::default()
        };
        Ok(Self {
            name: s.local_asr_model.clone(),
            language: s.language.clone(),
            threads: s.effective_threads(),
            session,
            options,
        })
    }
}

impl LocalStt for Recognizer {
    fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
        if samples.len() < 512 {
            return Ok(String::new());
        }
        Ok(self
            .session
            .run(samples, &self.options)?
            .text
            .trim()
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Нужны тестовые файлы из overlay_qa_models.py"]
    fn bilingual_smoke() {
        let settings = Settings {
            local_asr_model: "gigaam-v4-e2e-rnnt".into(),
            language: "auto".into(),
            ..Default::default()
        };
        let mut model = Recognizer::load(&settings).unwrap();
        let mut backup = crate::gigaam::GigaAm::load(&crate::paths::data_dir(), 2).unwrap();
        let english = crate::paths::data_dir().join("jfk.wav");
        let short_en = &crate::read_wav_mono_16k(english.to_str().unwrap())[..40000];
        let text = model.transcribe(short_en).unwrap();
        let checked = model.check_short_phrase(short_en, text.clone(), |samples| {
            backup.transcribe(samples).ok()
        });
        assert_eq!(checked, text);
        assert!(checked.to_lowercase().contains("fellow"), "{checked}");
        for (file, expected) in [
            ("tests/synthetic-ru.wav", "погода"),
            (english.to_str().unwrap(), "country"),
            ("tests/synthetic-second-ru.wav", "фраза"),
        ] {
            let audio = crate::read_wav_mono_16k(file);
            let text = model.transcribe(&audio).unwrap();
            let result =
                model.check_short_phrase(&audio, text, |samples| backup.transcribe(samples).ok());
            assert!(result.to_lowercase().contains(expected), "{file}: {result}");
        }
    }

    #[test]
    #[ignore = "Нужны установленные модели и тестовые WAV в VOXFLOW_ASR_TEST"]
    fn catalog_wav() {
        let root = std::path::PathBuf::from(std::env::var("VOXFLOW_ASR_TEST").unwrap());
        let filter = std::env::var("VOXFLOW_ASR_MODEL").ok();
        let mut runs = 0;
        for m in models::list() {
            if filter.as_ref().is_some_and(|f| f != &m.name) || !m.installed {
                continue;
            }
            for lang in ["ru", "en", "auto"] {
                let baseline = match m.name.as_str() {
                    models::GIGAAM_FP32_NAME | models::GIGAAM_NAME => lang == "ru",
                    models::PARAKEET_NAME => lang == "en",
                    _ => false,
                };
                if !baseline && models::selected_label(&m.name, lang).is_none() {
                    continue;
                }
                let s = Settings {
                    local_asr_model: m.name.clone(),
                    language: lang.into(),
                    ..Default::default()
                };
                let threads = s.effective_threads() as usize;
                let mut model: Box<dyn LocalStt> = match m.name.as_str() {
                    models::GIGAAM_FP32_NAME => Box::new(
                        crate::gigaam::GigaAm::load_files(
                            &models::gigaam_fp32_dir(),
                            threads,
                            &crate::gigaam::FP32_FILES,
                        )
                        .unwrap(),
                    ),
                    models::GIGAAM_NAME => Box::new(
                        crate::gigaam::GigaAm::load(&crate::paths::gigaam_dir(), threads).unwrap(),
                    ),
                    models::PARAKEET_NAME => Box::new(
                        crate::parakeet::Parakeet::load(&crate::paths::parakeet_dir(), threads)
                            .unwrap(),
                    ),
                    _ => Box::new(Recognizer::load(&s).unwrap()),
                };
                let mut count = 0;
                for file in std::fs::read_dir(&root).unwrap() {
                    let path = file.unwrap().path();
                    let name = path.file_name().unwrap().to_string_lossy();
                    if !name.ends_with(".wav") || !(name.starts_with(lang) || lang == "auto") {
                        continue;
                    }
                    let audio = crate::read_wav_mono_16k(path.to_str().unwrap());
                    let start = std::time::Instant::now();
                    let text = model.transcribe(&audio).unwrap();
                    println!(
                        "ASR\t{}\t{lang}\t{name}\t{}\t{text}",
                        m.name,
                        start.elapsed().as_millis()
                    );
                    assert!(!text.is_empty(), "{} {name}", m.name);
                    count += 1;
                }
                assert!(count > 0, "нет WAV для {lang}");
                runs += count;
            }
        }
        assert!(runs > 0);
    }
}
