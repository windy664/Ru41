//! AI 智慧课程（新形态课，polymas/kg-ai-run 系统）—— 对应 fuckZHS `fucker.py` 的
//! AI 课程方法组（getAiKnowlegePoints / listKnowledgeResources / aiResourseComplete /
//! reportAiVideoProcess / fuckAiCourse / fuckAiVideo）。
//!
//! 课程形态：知识图谱。course-basic 返回 cakeThemeList（主题 → 知识点），
//! 每个知识点下有若干资源：
//! - 文本(2,1) / PPT(1,4) / 其他 → `studyRecord/completed` 标记完成
//! - 视频(1,3) / 课程视频(2,2) → `studyRecord/report` 按 2 秒节奏上报进度
//! 考试部分不自动处理（原版 no_exam 路径）。

use std::sync::Arc;

use rand::Rng as _;
use serde_json::{Value, json};

use super::error::{Result, ZhsError};
use super::events::{CourseEvent, Emitter, PauseToken, StopHandle, StopToken, sleep_or_stop};
use super::session::ZhsSession;

const AI_BASE: &str = "https://kg-ai-run.zhihuishu.com/run/gateway/t";
const INIT_VIDEO_URL: &str = "https://newbase.zhihuishu.com/video/initVideo";
const COURSE_BASIC_URL: &str = "/stu/knowledge-study/course-basic";
const LIST_RESOURCE_URL: &str = "/stu/resources/list-knowledge-resource";
const COMPLETED_URL: &str = "/stu/studyRecord/completed";
const REPORT_URL: &str = "/stu/studyRecord/report";
const VIDEO_TIME_URL: &str = "/stu/resources-lab/get-video-time";

const STUDY_HEADERS: &[(&str, &str)] = &[
    ("Origin", "https://studyh5.zhihuishu.com"),
    ("Referer", "https://studyh5.zhihuishu.com/"),
];

/// 知识点下的一个资源（已拍平关键字段）。
#[derive(Debug, Clone)]
struct AiResource {
    knowledge_id: String,
    resources_uid: String,
    file_id: String,
    name: String,
    /// resourcesType
    rtype: i64,
    /// resourcesDistributeType
    dist: i64,
    /// 视频时长（秒，resourcesTime 字符串解析）
    duration: i64,
    /// 已观看秒数（服务器记录）——用于跳过已看完的视频，防重复上报
    last_watch: i64,
}

impl AiResource {
    fn is_video(&self) -> bool {
        // 原版：type 1 + dist 3 = 视频；type 2 + dist 2 = 智慧树课程视频
        (self.rtype == 1 && self.dist == 3) || (self.rtype == 2 && self.dist == 2)
    }
}

/// 获取 AI 智慧课程列表（flipped/home-course-list）。
/// 返回对象数组（name/id/kind/classId），直接供前端与启动命令使用。
pub async fn get_ai_course_list(session: &ZhsSession) -> Result<Vec<Value>> {
    let resp = session.ai_course_list().await?;
    let mut out = Vec::new();
    if let Some(list) = resp["data"].as_array() {
        for c in list {
            let name = c["courseName"].as_str().unwrap_or("").to_string();
            let id = json_str(&c["courseId"]);
            let class_id = json_str(&c["classId"]);
            if !id.is_empty() && !class_id.is_empty() {
                out.push(json!({
                    "name": name,
                    "id": id,
                    "kind": "ai",
                    "class_id": class_id,
                }));
            }
        }
    }
    Ok(out)
}

/// AI 智慧课程执行器。
pub struct AiCourseRunner {
    pub session: Arc<ZhsSession>,
    /// 播放倍速（<= 0 时取 1.0——AI 课视频原版按 speed*2 步进，保守起步）
    pub speed: f64,
    /// 单课时限（秒，0 = 不限）
    pub limit_seconds: u64,
    pub stop: StopToken,
    pub pause: PauseToken,
    course_id: String,
    class_id: String,
    /// 本轮累计学习秒数（时限用，与 zhidao/hike 一致）
    fucked_time: u64,
    /// 伪装观看后台任务的终止句柄（与 zhidao/hike 一致，防残留请求）
    fake_watch_guard: std::sync::Mutex<Option<Arc<StopHandle>>>,
}

impl AiCourseRunner {
    pub fn new(
        session: Arc<ZhsSession>,
        speed: f64,
        limit_minutes: u64,
        stop: StopToken,
        pause: PauseToken,
        course_id: String,
        class_id: String,
    ) -> Self {
        Self {
            session,
            speed: if speed > 0.0 { speed } else { 1.0 },
            limit_seconds: limit_minutes * 60,
            stop,
            pause,
            course_id,
            class_id,
            fucked_time: 0,
            fake_watch_guard: std::sync::Mutex::new(None),
        }
    }

    fn base(&self, path: &str) -> String {
        format!("{AI_BASE}{path}")
    }

    /// 单课时限检查（与 zhidao/hike 一致）。
    fn check_limit(&self) -> Result<()> {
        if self.limit_seconds > 0 && self.fucked_time >= self.limit_seconds {
            return Err(ZhsError::TimeLimit);
        }
        Ok(())
    }

    /// 课程结构：主题 → 知识点列表（对应原版 getAiKnowlegePoints）。
    async fn course_basic(&self) -> Result<Value> {
        let resp = self
            .session
            .ai_query(
                &self.base(COURSE_BASIC_URL),
                &json!({ "courseId": self.course_id, "classId": self.class_id }),
                Some(200),
            )
            .await?;
        Ok(resp["data"].clone())
    }

    /// 知识点下的资源列表（对应原版 listKnowledgeResources）。
    async fn list_resources(&self, knowledge_id: &str) -> Result<Vec<AiResource>> {
        let resp = self
            .session
            .ai_query(
                &self.base(LIST_RESOURCE_URL),
                &json!({
                    "courseId": self.course_id,
                    "classId": self.class_id,
                    "knowledgeId": knowledge_id,
                }),
                Some(200),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(list) = resp["data"]["resourceList"].as_array() {
            for r in list {
                let d = &r["resourcesDetail"];
                let dur = d["resourcesTime"]
                    .as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                out.push(AiResource {
                    knowledge_id: knowledge_id.to_string(),
                    resources_uid: json_str(&d["resourcesUid"]),
                    file_id: json_str(&d["resourcesFileId"]),
                    name: json_str(&d["resourcesName"]),
                    rtype: d["resourcesType"].as_i64().unwrap_or(0),
                    dist: d["resourcesDistributeType"].as_i64().unwrap_or(0),
                    duration: dur,
                    last_watch: d["lastWatchTime"].as_i64().unwrap_or(0),
                });
            }
        }
        Ok(out)
    }

    /// 标记资源完成（对应原版 aiResourseComplete）。
    async fn complete_resource(&self, r: &AiResource) -> Result<()> {
        self.session
            .ai_query(
                &self.base(COMPLETED_URL),
                &json!({
                    "courseId": self.course_id,
                    "classId": self.class_id,
                    "knowledgeId": r.knowledge_id,
                    "resourcesUid": r.resources_uid,
                    "watchUId": 1,
                }),
                Some(200),
            )
            .await?;
        Ok(())
    }

    /// 上报视频进度（对应原版 reportAiVideoProcess）。
    async fn report_video(&self, r: &AiResource, last_watch: i64) -> Result<()> {
        self.session
            .ai_query(
                &self.base(REPORT_URL),
                &json!({
                    "courseId": self.course_id,
                    "classId": self.class_id,
                    "fileId": r.file_id,
                    "knowledgeId": r.knowledge_id,
                    "lastWatchTime": last_watch,
                    "studyTotalTime": 10,
                    "shareCourseId": "",
                    "nodeType": 0,
                    "watchUId": 1,
                }),
                Some(200),
            )
            .await?;
        Ok(())
    }

    /// 查询视频时长（对应原版 get-video-time；失败回退资源列表的 resourcesTime）。
    async fn video_length(&self, r: &AiResource) -> i64 {
        let resp = self
            .session
            .ai_query(
                &self.base(VIDEO_TIME_URL),
                &json!({
                    "courseId": self.course_id,
                    "classId": self.class_id,
                    "videoIdList": [r.file_id.clone()],
                }),
                Some(200),
            )
            .await;
        if let Ok(v) = resp {
            if let Some(t) = v.pointer("/data/0/time").and_then(|t| t.as_i64()) {
                return t;
            }
        }
        r.duration
    }

    /// 刷 AI 视频（对应原版 fuckAiVideo）：每 2 秒上报一次，每次推进 2*speed 秒。
    async fn run_video(&mut self, r: &AiResource, emit: &Emitter) -> Result<()> {
        self.pause.wait_resume().await;
        let video_length = self.video_length(r).await.max(1);
        let end_time = (video_length as f64 * self.progress_target()).max(1.0) as i64;
        // 【防重复上报】起点取服务器记录的已观看位置，不从头重刷
        let mut played: i64 = r.last_watch.min(end_time);
        if played >= end_time {
            emit.emit(CourseEvent::Skipped {
                name: r.name.clone(),
                reason: "watched".into(),
            });
            return Ok(());
        }
        // 伪装真实观看
        self.watch_video_fake(&r.file_id);

        emit.emit(CourseEvent::VideoStart {
            video_id: r.file_id.clone(),
            name: r.name.clone(),
            played: played as f64,
            total: video_length as f64,
        });

        let mut end_retries = 0u32; // 终点上报失败重试计数（防无限重复提交）
        while played < end_time {
            if sleep_or_stop(2.0, &self.stop).await {
                return Err(ZhsError::Stopped);
            }
            if self.pause.is_paused() {
                emit.emit(CourseEvent::VideoProgress {
                    video_id: r.file_id.clone(),
                    played: played as f64,
                    total: end_time as f64,
                    paused: true,
                    quiz: false,
                });
                continue;
            }
            // 原版节奏：played += round(speed*2)，每 2 秒一次
            played = ((played as f64 + self.speed * 2.0).round() as i64).min(end_time);
            self.fucked_time += 2; // 上报节奏 2 秒，时限按真实时间累计
            self.check_limit()?;
            let reached_end = played >= end_time;
            // 上报（终点失败时限次重试，非终点失败下个周期再试）
            let outcome = loop {
                match self.report_video(r, played).await {
                    Ok(()) => break "ok".to_string(),
                    Err(ZhsError::Captcha) => {
                        emit.emit(CourseEvent::CaptchaRequired);
                        return Err(ZhsError::Captcha);
                    }
                    Err(ZhsError::Stopped) => return Err(ZhsError::Stopped),
                    Err(ZhsError::TimeLimit) => return Err(ZhsError::TimeLimit),
                    Err(e) => {
                        if reached_end && end_retries < 5 {
                            end_retries += 1;
                            emit.emit(CourseEvent::warn(format!(
                                "终点进度上报失败（第 {end_retries}/5 次重试）: {e}"
                            )));
                            if sleep_or_stop(3.0, &self.stop).await {
                                return Err(ZhsError::Stopped);
                            }
                            continue;
                        }
                        break format!("fail: {e}");
                    }
                }
            };
            if outcome == "ok" {
                if reached_end {
                    // 【防 -12】终点上报成功必须退出，不能原地打转重复提交
                    break;
                }
            } else {
                emit.emit(CourseEvent::warn(format!(
                    "AI 视频进度上报失败（{}）",
                    if reached_end {
                        "本视频将不计入完成，下轮重刷"
                    } else {
                        "将在下个周期重试"
                    }
                )));
                if reached_end {
                    // 不发 VideoDone：服务器没记录末段进度，标记完成会导致下轮重刷
                    return Ok(());
                }
            }
            emit.emit(CourseEvent::VideoProgress {
                video_id: r.file_id.clone(),
                played: played as f64,
                total: end_time as f64,
                paused: false,
                quiz: false,
            });
        }
        let tail = {
            let v = rand::rng().random::<f64>() + 1.0;
            v
        };
        if sleep_or_stop(tail, &self.stop).await {
            return Err(ZhsError::Stopped);
        }
        emit.emit(CourseEvent::VideoDone {
            video_id: r.file_id.clone(),
            name: r.name.clone(),
        });
        Ok(())
    }

    /// 完成阈值：AI 课的资源以上报满时长/标记完成计，固定刷满 100%。
    fn progress_target(&self) -> f64 {
        1.0
    }

    /// 伪装视频观看（与共享课同一 initVideo 体系）。
    fn watch_video_fake(&self, file_id: &str) {
        let session = self.session.clone();
        let file_id = file_id.to_string();
        let stop = self.stop.clone();
        let pause = self.pause.clone();
        let mut guard = self.fake_watch_guard.lock().unwrap();
        if let Some(old) = guard.take() {
            old.stop();
        }
        let handle = Arc::new(StopHandle::new());
        *guard = Some(handle.clone());
        drop(guard);
        let task_stop = handle.token();
        tokio::spawn(async move {
            let query = vec![
                ("jsonpCallBack".to_string(), "result".to_string()),
                ("videoID".to_string(), file_id.clone()),
                ("_".to_string(), super::session::now_ms().to_string()),
            ];
            let text = tokio::select! {
                _ = stop.wait() => return,
                _ = task_stop.wait() => return,
                r = session.get_text(INIT_VIDEO_URL, &query, STUDY_HEADERS) => match r { Ok(t) => t, Err(_) => return },
            };
            if pause.is_paused() {
                return;
            }
            let Some(line_url) = text
                .strip_prefix("result(")
                .and_then(|t| t.strip_suffix(')'))
                .and_then(|inner| serde_json::from_str::<Value>(inner).ok())
                .and_then(|v| v.pointer("/result/lines/0/lineUrl").cloned())
                .and_then(|u| u.as_str().map(|s| s.to_string()))
            else {
                return;
            };
            tokio::select! {
                _ = stop.wait() => {}
                _ = task_stop.wait() => {}
                _ = session.get_text_prefix(&line_url, 64 * 1024, STUDY_HEADERS) => {}
            }
        });
    }

    /// 刷整门 AI 课程（对应原版 fuckAiCourse，考试部分跳过）。
    pub async fn run_course(&mut self, emit: &Emitter) -> Result<()> {
        let data = self.course_basic().await?;
        let course_name = data["courseName"].as_str().unwrap_or("AI 课程").to_string();
        emit.emit(CourseEvent::logc(
            "start_course",
            format!("开始刷课：{course_name}"),
            course_name.clone(),
        ));

        let themes = data["cakeThemeList"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if themes.is_empty() {
            emit.emit(CourseEvent::warn("课程还没有知识点内容"));
            return Ok(());
        }
        for theme in &themes {
            let theme_name = theme["themeName"].as_str().unwrap_or("");
            emit.emit(CourseEvent::Chapter {
                name: theme_name.to_string(),
            });
            let knowledge_list = theme["knowledgeList"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for k in &knowledge_list {
                let knowledge_id = json_str(&k["knowledgeId"]);
                let knowledge_name = json_str(&k["knowledgeName"]);
                if knowledge_id.is_empty() {
                    continue;
                }
                emit.emit(CourseEvent::Lesson {
                    name: knowledge_name.clone(),
                });
                // 已学满的知识点跳过
                let progress = k["studyProgress"].as_f64().unwrap_or(0.0);
                if progress >= 100.0 {
                    emit.emit(CourseEvent::Skipped {
                        name: knowledge_name.clone(),
                        reason: "watched".into(),
                    });
                    continue;
                }
                let resources = match self.list_resources(&knowledge_id).await {
                    Ok(r) => r,
                    Err(ZhsError::Stopped) => return Err(ZhsError::Stopped),
                    Err(ZhsError::Captcha) => {
                        emit.emit(CourseEvent::CaptchaRequired);
                        return Err(ZhsError::Captcha);
                    }
                    Err(ZhsError::TimeLimit) => {
                        emit.emit(CourseEvent::LimitReached);
                        return Ok(());
                    }
                    Err(e) => {
                        emit.emit(CourseEvent::warn(format!(
                            "知识点 {knowledge_name} 资源获取失败（跳过）: {e}"
                        )));
                        continue;
                    }
                };
                for r in &resources {
                    if r.is_video() {
                        if r.duration <= 0 {
                            // 无时长信息的视频跳过（避免死循环）
                            emit.emit(CourseEvent::Skipped {
                                name: r.name.clone(),
                                reason: "resource".into(),
                            });
                            continue;
                        }
                        match self.run_video(r, emit).await {
                            Ok(()) => {}
                            Err(ZhsError::Stopped) => return Err(ZhsError::Stopped),
                            Err(ZhsError::Captcha) => {
                                emit.emit(CourseEvent::CaptchaRequired);
                                return Err(ZhsError::Captcha);
                            }
                            Err(ZhsError::TimeLimit) => {
                                emit.emit(CourseEvent::LimitReached);
                                return Ok(());
                            }
                            Err(e) => {
                                emit.emit(CourseEvent::fail(format!("视频 {} 失败: {e}", r.name)));
                            }
                        }
                    } else {
                        // 文本 / PPT / 其他资源：标记完成（原版 aiResourseComplete）
                        match self.complete_resource(r).await {
                            Ok(()) => {
                                emit.emit(CourseEvent::Skipped {
                                    name: r.name.clone(),
                                    reason: "resource".into(),
                                });
                            }
                            Err(ZhsError::Stopped) => return Err(ZhsError::Stopped),
                            Err(ZhsError::Captcha) => {
                                emit.emit(CourseEvent::CaptchaRequired);
                                return Err(ZhsError::Captcha);
                            }
                            Err(ZhsError::TimeLimit) => {
                                emit.emit(CourseEvent::LimitReached);
                                return Ok(());
                            }
                            Err(e) => {
                                emit.emit(CourseEvent::warn(format!(
                                    "资源 {} 完成标记失败（跳过）: {e}",
                                    r.name
                                )));
                            }
                        }
                        let pause = rand::rng().random::<f64>() + 0.5;
                        if sleep_or_stop(pause, &self.stop).await {
                            return Err(ZhsError::Stopped);
                        }
                    }
                }
            }
        }
        emit.emit(CourseEvent::done(
            "course_finished",
            format!("课程 {course_name} 已完成"),
        ));
        Ok(())
    }
}

fn json_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手动运行的实测：用本机登录态调 AI 课列表，验证真实返回（本机路径，CI 跳过）。
    #[test]
    #[ignore]
    fn test_ai_course_list_live() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let session = ZhsSession::new().unwrap();
            let raw = std::fs::read_to_string(
                "C:/Users/Declan He/AppData/Roaming/com.declanhe.fuckzhihuishupro/cookies.json",
            )
            .unwrap();
            let v: Value = serde_json::from_str(&raw).unwrap();
            session.import_cookies(v).unwrap();
            match get_ai_course_list(&session).await {
                Ok(list) => println!("AI_LIST_OK: {list:?}"),
                Err(e) => println!("AI_LIST_FAIL: {e}"),
            }
        });
    }
}
