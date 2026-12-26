FROM python:3.13-slim
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt \
    && python -c "import duckdb; duckdb.sql('INSTALL httpfs')"
COPY deliver.py .
CMD ["python", "deliver.py"]
