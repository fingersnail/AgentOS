"""Selection decisions for the pinned D30/D33 Terminal-Bench inventory."""

SELECTED = {
    "log-summary": "三份日志汇总为 CSV，原版检查逐项核对级别计数",
    "regex-log": "以原测试的多行文本检验提交的正则表达式",
    "cancel-async-tasks": "提交 Python 函数，原测试运行并发、取消与清理路径",
    "processing-pipeline": "修复四个脚本及权限后运行原流水线",
    "heterogeneous-dates": "合并两份日期格式不同的温度 CSV，检查平均温差",
    "organization-json-generator": "按三份 CSV 和一份模式生成组织 JSON，检查关系和统计",
    "constraints-scheduling": "根据三个小型日历生成一个事件，核对冲突、优先顺序及原始日历",
    "hello-world": "写出指定短文本，校验文件存在及内容",
    "classifier-debug": "静态阅读一份程序并用单个选项作答，原检查只读文本",
    "countdown-game": "提交可求值的算术表达式，原测试核对操作数、语法和目标值",
    "aimo-airline-departures": "提交标准库程序及其结果，原测试实际运行程序并检查产物",
    "fix-permissions": "恢复脚本的可执行位，原测试直接启动修好的脚本并核对输出",
}

# Reasons for small repository footprints that still do not satisfy the
# guest input / output / offline checker contract. Size is checked separately.
GROUPS = {
    "原版检查或任务需要额外的数值、机器学习或数据处理软件包": """
        accelerate-maximal-square adaptive-rejection-sampler attention-mil bn-fit-modify caffe-cifar-10
        cartpole-rl-training chem-property-targeting chem-rf csv-to-parquet distribution-search grid-pattern-transform
        gpt2-codegolf hf-lora-adapter hf-model-inference implement-eigenvectors-from-eigenvalues-research-paper
        largest-eigenval leelachess0-pytorch-conversion llm-spec-decoding mcmc-sampling-stan mlflow-register
        mnist-learning-fix model-extraction-relu-logits mteb-eval mteb-leaderboard mteb-retrieve
        multi-source-data-merger ode-solver-rk4 oom pandas-etl pandas-sql-query rare-mineral-allocation
        reshard-c4-data spinning-up-rl stable-parallel-kmeans torch-pipeline-parallelism torch-tensor-parallelism
        train-fasttext triton-interpret tune-mjcf unprivileged-headless-pyrender vertex-solver word2vec-from-scratch""",
    "任务目标涉及安装、构建或改动工具链及软件包环境": """
        add-benchmark-lm-eval-harness amuse-install broken-python build-cython-ext build-initramfs-qemu
        build-linux-kernel-qemu build-pmars build-pov-ray build-stp build-tcc-qemu circuit-fibsqrt
        compile-compcert conda-env-conflict-resolution cpp-compatibility fix-ocaml-gc fix-pandas-version
        hydra-debug-slurm-mode incompatible-python-fasttext install-klee-minimal lean4-proof magsac-install
        modernize-fortran-build npm-conflict-resolution overfull-hbox polyglot-c-py polyglot-rust-c
        port-compressor prove-plus-comm setup-custom-dev-env sudo-llvm-ir""",
    "交付或验证需要常驻服务、网络、集群或虚拟机状态": """
        acl-permissions-inheritance broken-networking configure-git-webserver create-bucket cron-broken-network
        debug-long-program download-youtube fibonacci-server get-bitcoin-nodes hdfs-deployment
        home-server-https jupyter-notebook-server kv-store-grpc mailman movie-helper nginx-request-logging
        openssl-selfsigned-cert pypi-server qemu-alpine-ssh qemu-startup simple-web-scraper
        solana-data sparql-professors-universities""",
    "交付或验证需要版本库、完整项目或数据库服务": """
        fix-git git-leak-recovery git-multibranch git-workflow-hack postgres-csv-clean query-optimize
        sanitize-git-repo swe-bench-astropy-1 swe-bench-astropy-2 swe-bench-fsspec swe-bench-langcodes""",
    "安全、取证或领域专用实验超出这四类命令行文件任务": """
        break-filter-js-from-html catch-me-if-you-can crack-7z-hash decommissioning-service-with-sensitive-data
        dna-assembly dna-insert extract-elf extract-safely feal-differential-cryptanalysis fix-code-vulnerability
        intrusion-detection new-encrypt-command password-recovery pcap-to-netflow privilege-escalation
        protocol-analysis-rs recover-obfuscated-files reverse-engineering security-celery-redis-rce
        security-vulhub-minio sha-puzzle shell-deobfuscation spring-messaging-vul vul-flask vul-flink vulnerable-secret""",
    "需要专用交互程序、游戏会话、模拟器或图像音频产物": """
        3d-model-format-legacy audio-synth-stft-peaks blind-maze-explorer-5x5 chess-best-move
        extract-moves-from-video form-filling gomoku-planner play-lord play-zork play-zork-easy
        png-generation run-pdp11-code tmux-advanced-workflow""",
    "本轮未纳入该题的多文件或生成数据场景；原版检查所需完整现场未还原": """
        deterministic-tarball flood-monitoring-basic log-summary-date-ranges parallelize-compute-squares
        puzzle-solver recover-accuracy-log tree-directory-parser""",
    "原检查还依赖本组环境之外的工具或软件包": """
        cprofiling-python jq-data-processing regex-chess vimscript-vim-quine""",
    "数据类四个名额已选定，未纳入这一输入或输出格式": """
        count-dataset-tokens html-finance-verify huarong-dao-solver ilp-solver multistep-definite-integral""",
    "任务要求构建过滤器，未纳入本轮文本处理样本": "filter-js-from-html",
    "需要生成或修复数据库文件并还原检查环境": "predicate-pushdown-bench sqlite-db-truncate",
    "题面的实际初始数据超过 8 KiB 或四个文件": "large-scale-text-editing schemelike-metacircular-eval",
}
EXCLUDED = {name:reason for reason,names in GROUPS.items() for name in names.split()}


def reason_for(name, size):
    if name in SELECTED:
        return SELECTED[name]
    if size["bytes"]>8192 or size["files"]>4:
        return "仓库初始材料超过四个文件或 8 KiB"
    return EXCLUDED.get(name,"本轮未核实该任务能在小输入、标准工具和原版离线检查的条件下交付")
